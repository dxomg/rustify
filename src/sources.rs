use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::Deserialize;
use thiserror::Error;

use crate::{
    config::{Config, Source},
    spotify::TrackInfo,
};

#[derive(Debug, Clone)]
pub struct AudioSource {
    pub url: String,
    pub headers: Vec<(String, String)>,
    /// Where the playable URL came from.
    pub via: Source,
    /// Short human description, e.g. "Deezer 30s preview" or "YouTube Music (m4a)".
    pub label: String,
    /// Deezer track ID when the URL is a BF_CBC_STRIPE-encrypted full track
    /// (used to derive the Blowfish decryption key).
    pub deezer_id: Option<u64>,
    /// Local cached audio file to play instead of fetching `url`.
    pub cached_path: Option<std::path::PathBuf>,
}

#[derive(Debug, Error)]
pub enum SourceError {
    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config error: {0}")]
    Config(#[from] crate::config::ConfigError),
    #[error("yt-dlp failed to start ({binary}): {err}")]
    YtdlpSpawn { binary: String, err: std::io::Error },
    #[error("could not download yt-dlp automatically: {0}")]
    YtdlpInstall(String),
    #[error("yt-dlp exited with status {status}: {stderr}")]
    YtdlpFailed { status: String, stderr: String },
    #[error("no matching Deezer track found for {0}")]
    NoDeezerMatch(String),
    #[error("no audio source found for {0}")]
    NoSource(String),
    #[error("deezer endpoint returned no stream URL")]
    EmptyDeezerStream,
    #[error("Deezer API rate limited (retry in {0}s); wait a moment before searching again")]
    RateLimited(u64),
}

const DEEZER_CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// Cache Deezer search responses briefly so preview/full resolution and retries
/// don't burn through Deezer's public API quota, while avoiding stale preview URLs.
fn deezer_cache() -> &'static Mutex<HashMap<String, (Instant, Vec<DeezerTrack>)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Vec<DeezerTrack>)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug, Deserialize)]
struct DeezerApiError {
    code: i32,
    message: String,
}

#[derive(Debug, Deserialize)]
struct DeezerSearch {
    #[serde(default)]
    data: Vec<DeezerTrack>,
    #[serde(default)]
    error: Option<DeezerApiError>,
}

#[derive(Debug, Deserialize, Clone)]
pub struct DeezerTrack {
    pub id: u64,
    pub title: String,
    pub duration: Option<i32>,
    pub preview: Option<String>,
    pub artist: DeezerArtist,
}

#[derive(Debug, Deserialize, Clone)]
pub struct DeezerArtist {
    pub name: String,
}

#[derive(Debug, Deserialize)]
struct YtdlpInfo {
    url: String,
    #[serde(default)]
    ext: Option<String>,
    #[serde(default)]
    acodec: Option<String>,
    #[serde(default)]
    http_headers: Option<std::collections::HashMap<String, String>>,
}

/// Search Deezer's public API and return candidates ranked against Spotify
/// metadata. Deezer's `artist:"..." track:"..."` syntax is brittle for artist
/// names with punctuation or accents (`AC/DC`, `P!nk`, `Beyoncé`, `Björk`),
/// so we fall back to plain `"artist title"` queries when the strict query
/// yields no strong match.
pub async fn deezer_search(
    client: &reqwest::Client,
    track: &TrackInfo,
) -> Result<Vec<DeezerTrack>, SourceError> {
    let artist = track.artists.first().cloned().unwrap_or_default();
    let title = track.name.as_str();
    let mut queries = vec![
        format!("artist:\"{artist}\" track:\"{title}\""),
        format!("{artist} {title}"),
        format!("{artist} - {title}"),
    ];
    if track.artists.len() > 1 {
        queries.push(format!("{} {title}", track.artists.join(" ")));
    }

    let mut items: Vec<DeezerTrack> = Vec::new();
    let mut seen: HashSet<u64> = HashSet::new();
    for query in &queries {
        let batch = deezer_search_once(client, track, query).await?;
        for item in batch {
            if seen.insert(item.id) {
                items.push(item);
            }
        }
        items.sort_by(|a, b| {
            score(track, b)
                .partial_cmp(&score(track, a))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // Stop once we have a high-confidence match (exact title + artist).
        if items.first().is_some_and(|d| score(track, d) >= 170.0) {
            break;
        }
    }
    Ok(items)
}

async fn deezer_search_once(
    client: &reqwest::Client,
    track: &TrackInfo,
    query: &str,
) -> Result<Vec<DeezerTrack>, SourceError> {
    if let Ok(cache) = deezer_cache().lock() {
        if let Some((cached_at, items)) = cache.get(query) {
            if cached_at.elapsed() < DEEZER_CACHE_TTL
                && !items
                    .iter()
                    .any(|d| preview_expiring(d.preview.as_deref().unwrap_or("")))
            {
                return Ok(items.clone());
            }
        }
    }

    let mut res = None;
    for attempt in 0..3 {
        let response = client
            .get("https://api.deezer.com/search/track")
            .query(&[("q", query), ("limit", "10")])
            .send()
            .await?;
        let status = response.status();
        if status.as_u16() == 429 {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(2)
                .clamp(1, 30);
            let body = response.text().await.unwrap_or_default();
            log::warn!("Deezer 429 on search ({body}); retry in {retry_after}s");
            if attempt == 2 {
                return Err(SourceError::RateLimited(retry_after));
            }
            tokio::time::sleep(Duration::from_secs(retry_after)).await;
            continue;
        }
        let parsed: DeezerSearch = response.error_for_status()?.json().await?;
        if let Some(err) = &parsed.error {
            let msg = err.message.to_ascii_lowercase();
            if err.code == 4 || msg.contains("quota") || msg.contains("limit") {
                log::warn!("Deezer quota error {}: {}", err.code, err.message);
                return Err(SourceError::RateLimited(5));
            }
            return Err(SourceError::NoSource(format!(
                "Deezer API error {}: {}",
                err.code, err.message
            )));
        }
        res = Some(parsed);
        break;
    }
    let Some(res) = res else {
        return Err(SourceError::RateLimited(2));
    };

    let mut items = res.data;
    items.sort_by(|a, b| {
        score(track, b)
            .partial_cmp(&score(track, a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    if let Ok(mut cache) = deezer_cache().lock() {
        cache.insert(query.to_string(), (Instant::now(), items.clone()));
    }
    Ok(items)
}

fn preview_expiring(url: &str) -> bool {
    let Some(rest) = url.split("exp=").nth(1) else {
        return false;
    };
    let Some(exp) = rest.split('~').next().and_then(|s| s.parse::<u64>().ok()) else {
        return false;
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    exp.saturating_sub(now) < 120
}

async fn fresh_deezer_preview(client: &reqwest::Client, id: u64) -> Result<String, SourceError> {
    let res: serde_json::Value = client
        .get(format!("https://api.deezer.com/track/{id}"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    res.get("preview")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .ok_or(SourceError::EmptyDeezerStream)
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

fn score(spotify: &TrackInfo, dz: &DeezerTrack) -> f64 {
    let st = norm(&spotify.name);
    let dt = norm(&dz.title);
    let sa = spotify
        .artists
        .iter()
        .map(|a| norm(a))
        .collect::<Vec<_>>()
        .join(" ");
    let da = norm(&dz.artist.name);

    let mut s = 0.0;
    if st == dt {
        s += 100.0;
    } else if dt.contains(&st) || st.contains(&dt) {
        s += 60.0;
    } else if token_overlap(&st, &dt) > 0.5 {
        s += 30.0;
    }
    if sa == da {
        s += 80.0;
    } else if sa.contains(&da) || da.contains(&sa) {
        s += 50.0;
    } else if token_overlap(&sa, &da) > 0.4 {
        s += 20.0;
    }
    if let (Some(dur), sd) = (dz.duration, spotify.duration_ms / 1000) {
        s -= ((dur - sd).abs() as f64 / 10.0).min(20.0);
    }
    s
}

fn token_overlap(a: &str, b: &str) -> f64 {
    let aa: std::collections::HashSet<_> = a.split_whitespace().collect();
    let bb: std::collections::HashSet<_> = b.split_whitespace().collect();
    if aa.is_empty() || bb.is_empty() {
        return 0.0;
    }
    let common = aa.intersection(&bb).count() as f64;
    common / aa.len().max(bb.len()) as f64
}

fn fill_template(
    template: &str,
    dz: &DeezerTrack,
    track: &TrackInfo,
    cfg: &Config,
    quality: &str,
) -> String {
    let artist = dz.artist.name.clone();
    let isrc = track.isrc.clone().unwrap_or_default();
    let token = cfg.deezer_token.clone().unwrap_or_default();
    template
        .replace("{id}", &urlencoding::encode(&dz.id.to_string()))
        .replace("{token}", &urlencoding::encode(&token))
        .replace("{title}", &urlencoding::encode(&dz.title))
        .replace("{artist}", &urlencoding::encode(&artist))
        .replace("{isrc}", &urlencoding::encode(&isrc))
        .replace("{quality}", &urlencoding::encode(quality))
}

async fn deezer_full(
    client: &reqwest::Client,
    track: &TrackInfo,
    cfg: &Config,
) -> Result<AudioSource, SourceError> {
    let template = cfg
        .deezer_full_url_template
        .as_deref()
        .ok_or_else(|| SourceError::NoDeezerMatch("no Deezer full-track endpoint configured".into()))?;
    let quality = cfg.audio_quality.deezer_hint();
    let candidates = deezer_search(client, track).await?;
    let dz = candidates
        .first()
        .ok_or_else(|| SourceError::NoDeezerMatch(track.display()))?;
    let endpoint = fill_template(template, dz, track, cfg, quality);
    let text = client
        .get(&endpoint)
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let trimmed = text.trim();
    let url = if trimmed.starts_with('{') {
        let v: serde_json::Value = serde_json::from_str(trimmed)?;
        v.get("url")
            .or_else(|| v.get("stream_url"))
            .and_then(|u| u.as_str())
            .ok_or(SourceError::EmptyDeezerStream)?
            .to_string()
    } else {
        trimmed.to_string()
    };
    if url.is_empty() {
        return Err(SourceError::EmptyDeezerStream);
    }
    Ok(AudioSource {
        url,
        headers: Vec::new(),
        via: Source::Deezer,
        label: format!("Deezer full track (id {})", dz.id),
        deezer_id: None,
        cached_path: None,
    })
}

/// Ask a dzmedia proxy (e.g. https://lufts-dzmedia.fly.dev) for a
/// full-length Deezer stream URL. The proxy takes Deezer track ids plus a list
/// of preferred formats and returns the Deezer media JSON containing streamable URLs.
async fn dzmedia(
    client: &reqwest::Client,
    track: &TrackInfo,
    cfg: &Config,
) -> Result<AudioSource, SourceError> {
    let Some(endpoint) = cfg
        .dzmedia_url
        .as_ref()
        .map(|b| b.trim_end_matches('/').to_string())
    else {
        return Err(SourceError::NoDeezerMatch("no dzmedia endpoint configured".into()));
    };
    let formats = cfg.audio_quality.dzmedia_formats();
    let candidates = deezer_search(client, track).await?;
    if candidates.is_empty() {
        return Err(SourceError::NoDeezerMatch(track.display()));
    }

    let mut last_err = String::new();
    // A candidate may be a valid Deezer track yet fail on the proxy (e.g. a
    // cover or a version the license token can't serve), so try the top few.
    for dz in candidates.iter().take(5) {
        let body = serde_json::json!({
            "formats": formats,
            "ids": [dz.id]
        });
        let res = client
            .post(format!("{endpoint}/get_url"))
            .json(&body)
            .send()
            .await;
        let text = match res {
            Ok(r) if r.status().is_success() => match r.text().await {
                Ok(t) => t,
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            },
            Ok(r) => {
                last_err = format!("HTTP {}", r.status());
                continue;
            }
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        let trimmed = text.trim();

        // The proxy returns the raw JSON body from media.deezer.com:
        // {"data":[{"media":[{"format":"FLAC","sources":[{"url":"https://..."}]}]}]}
        // or {"errors":[{"code":1002,"message":"..."}]}
        let url = if trimmed.starts_with('{') {
            match serde_json::from_str::<serde_json::Value>(trimmed) {
                Ok(v) => {
                    if let Some(errs) = v.get("errors").and_then(|e| e.as_array()) {
                        let first = errs.iter().next();
                        let code = first.and_then(|e| e.get("code")).and_then(|c| c.as_i64());
                        let msg = first
                            .and_then(|e| e.get("message"))
                            .and_then(|m| m.as_str())
                            .unwrap_or("unknown dzmedia error");
                        let code_str = code.map(|c| c.to_string()).unwrap_or_default();
                        last_err = format!("dzmedia error ({code_str}): {msg}");
                        continue;
                    }
                    v.get("data")
                        .and_then(|d| d.as_array())
                        .and_then(|arr| arr.iter().next())
                        .and_then(|item| item.get("media"))
                        .and_then(|m| m.as_array())
                        .and_then(|arr| arr.iter().next())
                        .and_then(|item| item.get("sources"))
                        .and_then(|s| s.as_array())
                        .and_then(|arr| arr.iter().next())
                        .and_then(|s| s.get("url"))
                        .and_then(|u| u.as_str())
                        .map(str::to_string)
                        .unwrap_or_default()
                }
                Err(e) => {
                    last_err = e.to_string();
                    continue;
                }
            }
        } else {
            trimmed.to_string()
        };

        if !url.is_empty() {
            return Ok(AudioSource {
                url,
                headers: Vec::new(),
                via: Source::Deezer,
                label: format!("Deezer full track via dzmedia (id {})", dz.id),
                deezer_id: Some(dz.id),
                cached_path: None,
            });
        }
        last_err = "empty stream URL".to_string();
    }

    Err(SourceError::NoSource(format!(
        "no dzmedia stream for {} ({last_err})",
        track.display()
    )))
}

/// Deezer 30s preview from the official public API.
async fn deezer_preview(
    client: &reqwest::Client,
    track: &TrackInfo,
) -> Result<AudioSource, SourceError> {
    let candidates = deezer_search(client, track).await?;
    let dz = candidates
        .iter()
        .find(|d| d.preview.as_ref().is_some_and(|u| !u.is_empty()))
        .ok_or_else(|| SourceError::NoDeezerMatch(track.display()))?;
    let mut url = dz.preview.clone().unwrap();
    if preview_expiring(&url) {
        if let Ok(fresh) = fresh_deezer_preview(client, dz.id).await {
            url = fresh;
        }
    }
    Ok(AudioSource {
        url,
        headers: Vec::new(),
        via: Source::Preview,
        label: "Deezer 30s preview (official API)".to_string(),
        deezer_id: None,
        cached_path: None,
    })
}

/// Resolve the yt-dlp binary: use the configured override, or automatically
/// download and refresh a standalone binary in rustify's config directory.
pub async fn ytdlp_binary(cfg: &Config) -> Result<PathBuf, SourceError> {
    if let Some(override_bin) = &cfg.ytdlp_binary {
        return Ok(PathBuf::from(override_bin));
    }
    static MANAGED: OnceLock<PathBuf> = OnceLock::new();
    if let Some(path) = MANAGED.get() {
        return Ok(path.clone());
    }
    let dir = crate::config::Config::dir()?.join("bin");
    let exe = if cfg!(windows) { "yt-dlp.exe" } else { "yt-dlp" };
    let expected = dir.join(exe);
    let fresh = std::fs::metadata(&expected).ok().and_then(|m| m.modified().ok()).is_some_and(
        |t| t.elapsed().unwrap_or(Duration::MAX) < Duration::from_secs(14 * 24 * 3600),
    );
    let path = if fresh {
        expected
    } else {
        let asset = if cfg!(windows) {
            "yt-dlp.exe"
        } else if cfg!(target_os = "macos") {
            "yt-dlp_macos"
        } else {
            "yt-dlp_linux"
        };
        log::info!("Downloading {asset} to {}…", dir.display());
        let client = reqwest::Client::builder()
            .user_agent("rustify/0.1")
            .build()?;
        let release: serde_json::Value = client
            .get("https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest")
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        let url = release
            .get("assets")
            .and_then(|a| a.as_array())
            .and_then(|assets| assets.iter().find(|a| a["name"].as_str() == Some(asset)))
            .and_then(|a| a["browser_download_url"].as_str())
            .ok_or_else(|| SourceError::YtdlpInstall(format!("release asset {asset} not found")))?;
        let bytes = client
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        std::fs::create_dir_all(&dir)?;
        let tmp = dir.join(format!("{exe}.part"));
        std::fs::write(&tmp, &bytes)?;
        std::fs::rename(&tmp, &expected)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&expected, std::fs::Permissions::from_mode(0o755))?;
        }
        log::info!("Installed yt-dlp ({})", release["tag_name"].as_str().unwrap_or("?"));
        expected
    };
    let _ = MANAGED.set(path.clone());
    Ok(path)
}

/// Container extensions rustify can decode. WebM is handled via our
/// Symphonia MKV + pure-Rust Opus decoder (`opus_webm`).
const DECODABLE_EXTS: &[&str] = &[
    "m4a", "mp4", "m4b", "mp3", "ogg", "opus", "flac", "wav", "aac", "aiff", "aif", "webm",
];
const SAFE_YTDLP_FORMAT: &str = "bestaudio[ext=m4a]/bestaudio[ext=mp3]/bestaudio[ext=m4a]";

async fn run_ytdlp(binary: &std::path::Path, query: &str, format: &str) -> Result<YtdlpInfo, SourceError> {
    let output = tokio::process::Command::new(binary)
        .args(["--no-playlist", "--no-warnings", "-f", format, "-j", query])
        .output()
        .await
        .map_err(|err| SourceError::YtdlpSpawn {
            binary: binary.display().to_string(),
            err,
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let hint = if stderr.contains("429") || stderr.to_ascii_lowercase().contains("rate limit") {
            " (YouTube rate limit — wait a bit or configure yt-dlp cookies)"
        } else {
            ""
        };
        return Err(SourceError::YtdlpFailed {
            status: output.status.to_string(),
            stderr: format!("{stderr}{hint}"),
        });
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

async fn ytm(track: &TrackInfo, cfg: &Config) -> Result<AudioSource, SourceError> {
    let binary = ytdlp_binary(cfg).await?;
    let artist = track.artists.first().cloned().unwrap_or_default();
    let query = format!("{}:{artist} - {}", cfg.ytm_search_prefix, track.name);
    let format = cfg
        .ytdlp_format
        .clone()
        .unwrap_or_else(|| cfg.audio_quality.ytdlp_format().to_string());
    let mut info = run_ytdlp(&binary, &query, &format).await?;
    // If a custom format yielded an unusable container (e.g. mhtml), retry
    // with an MP4/AAC-only selector.
    let decodable = info
        .ext
        .as_deref()
        .is_some_and(|e| DECODABLE_EXTS.contains(&e.to_ascii_lowercase().as_str()));
    if !decodable {
        log::warn!(
            "yt-dlp returned unsupported container {:?}; retrying with {}",
            info.ext,
            SAFE_YTDLP_FORMAT
        );
        info = run_ytdlp(&binary, &query, SAFE_YTDLP_FORMAT).await?;
        let still_bad = info
            .ext
            .as_deref()
            .is_some_and(|e| !DECODABLE_EXTS.contains(&e.to_ascii_lowercase().as_str()));
        if still_bad {
            return Err(SourceError::YtdlpFailed {
                status: "unsupported audio format".into(),
                stderr: format!(
                    "yt-dlp returned {}.{} which cannot be decoded; set audio_quality to high or a custom ytdlp_format that selects m4a/mp3",
                    info.ext.as_deref().unwrap_or("?"),
                    info.acodec.as_deref().unwrap_or("?")
                ),
            });
        }
    }
    let headers = info
        .http_headers
        .map(|h| h.into_iter().collect())
        .unwrap_or_default();
    let label = match info.ext.as_deref() {
        Some(ext) => format!("YouTube Music audio ({ext})"),
        None => "YouTube Music audio".to_string(),
    };
    Ok(AudioSource {
        url: info.url,
        headers,
        via: Source::Ytm,
        label,
        deezer_id: None,
        cached_path: None,
    })
}

/// Resolve a playable audio URL for a Spotify track using the chosen source strategy.
/// Errors from individual sources are collected so the caller can explain what failed.
pub async fn resolve(
    client: &reqwest::Client,
    track: &TrackInfo,
    choice: Source,
    cfg: &Config,
) -> Result<AudioSource, SourceError> {
    let mut errors = Vec::new();
    let has_deezer_full = cfg.deezer_full_url_template.is_some();
    let has_dzmedia = cfg.dzmedia_url.is_some();

    match choice {
        Source::Deezer => {
            if has_dzmedia {
                match dzmedia(client, track, cfg).await {
                    Ok(s) => return Ok(s),
                    Err(e) => errors.push(format!("dzmedia: {e}")),
                }
            }
            if has_deezer_full {
                match deezer_full(client, track, cfg).await {
                    Ok(s) => return Ok(s),
                    Err(e) => errors.push(format!("Deezer full: {e}")),
                }
            }
            match deezer_preview(client, track).await {
                Ok(s) => return Ok(s),
                Err(e) => errors.push(format!("Deezer preview: {e}")),
            }
        }
        Source::Ytm => match ytm(track, cfg).await {
            Ok(s) => return Ok(s),
            Err(e) => errors.push(format!("YouTube Music: {e}")),
        },
        Source::Preview => match deezer_preview(client, track).await {
            Ok(s) => return Ok(s),
            Err(e) => errors.push(format!("Deezer preview: {e}")),
        },
        Source::Auto => {
            if has_dzmedia {
                match dzmedia(client, track, cfg).await {
                    Ok(s) => return Ok(s),
                    Err(e) => errors.push(format!("dzmedia: {e}")),
                }
            }
            if has_deezer_full {
                match deezer_full(client, track, cfg).await {
                    Ok(s) => return Ok(s),
                    Err(e) => errors.push(format!("Deezer full: {e}")),
                }
            }
            match ytm(track, cfg).await {
                Ok(s) => return Ok(s),
                Err(e) => errors.push(format!("YouTube Music: {e}")),
            }
            match deezer_preview(client, track).await {
                Ok(s) => return Ok(s),
                Err(e) => errors.push(format!("Deezer preview: {e}")),
            }
        }
    }
    Err(SourceError::NoSource(format!(
        "{} — tried: {}",
        track.display(),
        errors.join("; ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spotify() -> TrackInfo {
        TrackInfo {
            uri: "spotify:track:123".into(),
            name: "Around the World".into(),
            artists: vec!["Daft Punk".into()],
            artist_uris: Vec::new(),
            album: "Homework".into(),
            album_uri: None,
            duration_ms: 429_000,
            isrc: Some("GBAYE9700348".into()),
            cover_url: None,
        }
    }

    fn deezer(title: &str, artist: &str, duration: i32) -> DeezerTrack {
        DeezerTrack {
            id: 1,
            title: title.into(),
            duration: Some(duration),
            preview: None,
            artist: DeezerArtist {
                name: artist.into(),
            },
        }
    }

    #[test]
    fn scoring_prefers_exact_title_and_artist() {
        let exact = deezer("Around the World", "Daft Punk", 429);
        let remix = deezer("Around the World (Radio Edit)", "Daft Punk", 241);
        let other = deezer("Harder, Better, Faster, Stronger", "Daft Punk", 226);
        assert!(score(&spotify(), &exact) > score(&spotify(), &remix));
        assert!(score(&spotify(), &remix) > score(&spotify(), &other));
    }

    #[test]
    fn detects_expiring_signed_preview_urls() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(preview_expiring(&format!(
            "https://cdnt-preview.dzcdn.net/x.mp3?hdnea=exp={}~acl=/x*~hmac=abc",
            now + 30
        )));
        assert!(!preview_expiring(&format!(
            "https://cdnt-preview.dzcdn.net/x.mp3?hdnea=exp={}~acl=/x*~hmac=abc",
            now + 3600
        )));
        assert!(!preview_expiring("https://example.com/plain.mp3"));
    }

    #[test]
    fn template_replaces_placeholders() {
        let cfg = Config {
            deezer_token: Some("tok/en".into()),
            ..Config::default()
        };
        let url = fill_template(
            "https://example.com/{id}?token={token}&isrc={isrc}&q={quality}",
            &deezer("T", "A", 100),
            &spotify(),
            &cfg,
            "flac",
        );
        assert_eq!(
            url,
            "https://example.com/1?token=tok%2Fen&isrc=GBAYE9700348&q=flac"
        );
    }

    #[tokio::test]
    #[ignore = "requires network access to Deezer and dzmedia"]
    async fn resolves_tracks_with_punctuation_and_accents() {
        let client = reqwest::Client::builder()
            .user_agent("rustify/0.1")
            .build()
            .unwrap();
        let cfg = Config::default();
        let cases = [
            ("Beyoncé", "Halo"),
            ("P!nk", "So What"),
            ("AC/DC", "Thunderstruck"),
            ("Björk", "Jóga"),
        ];
        for (artist, name) in cases {
            let track = TrackInfo {
                uri: "spotify:track:test".into(),
                name: name.into(),
                artists: vec![artist.into()],
                artist_uris: Vec::new(),
                album: String::new(),
                album_uri: None,
                duration_ms: 240_000,
                isrc: None,
                cover_url: None,
            };
            let audio = resolve(&client, &track, Source::Deezer, &cfg)
                .await
                .unwrap_or_else(|e| panic!("{artist} - {name}: {e}"));
            assert_eq!(audio.via, Source::Deezer);
            assert!(audio.url.starts_with("https://"));
            assert!(audio.deezer_id.is_some());
            eprintln!("{artist} - {name}: {}", audio.label);
        }
    }
}
