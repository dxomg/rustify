use std::{
    fs,
    path::PathBuf,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use librespot_core::{
    authentication::Credentials, cache::Cache, config::SessionConfig, session::Session,
    spotify_uri::SpotifyUri,
};
use librespot_metadata::{Metadata, Playlist, Track};
use librespot_oauth::{OAuthClientBuilder, OAuthError, OAuthToken};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::config::{Config, ConfigError};

const OAUTH_SCOPES: &[&str] = &[
    "streaming",
    "user-read-private",
    "user-read-email",
    "playlist-read-private",
    "playlist-read-collaborative",
    "user-library-read",
];

#[derive(Debug, Error)]
pub enum SpotifyError {
    #[error("not logged in; run `rustify login` first")]
    NotLoggedIn,
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("Spotify error: {0}")]
    Core(#[from] librespot_core::Error),
    #[error("OAuth error: {0}")]
    OAuth(#[from] OAuthError),
    #[error("OAuth task failed: {0}")]
    Join(#[from] tokio::task::JoinError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("auth file JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid Spotify URI or query: {0}")]
    InvalidUri(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Auth {
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    expires_at: u64,
}

impl Auth {
    fn from_oauth(token: &OAuthToken) -> Self {
        let ttl = token
            .expires_at
            .saturating_duration_since(std::time::Instant::now());
        let expires_at = SystemTime::now()
            .checked_add(ttl)
            .unwrap_or_else(SystemTime::now)
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        Self {
            access_token: token.access_token.clone(),
            refresh_token: token.refresh_token.clone(),
            expires_at,
        }
    }

    fn needs_refresh(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs();
        self.expires_at.saturating_sub(now) < 60
    }
}

fn auth_path() -> Result<PathBuf, SpotifyError> {
    Ok(Config::dir()?.join("auth.json"))
}

fn load_auth() -> Result<Option<Auth>, SpotifyError> {
    let path = auth_path()?;
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(serde_json::from_str(&fs::read_to_string(path)?)?))
}

fn save_auth(auth: &Auth) -> Result<(), SpotifyError> {
    let dir = Config::dir()?;
    fs::create_dir_all(&dir)?;
    let mut opts = fs::File::options();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    serde_json::to_writer_pretty(opts.open(auth_path()?)?, auth)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct TrackInfo {
    pub uri: String,
    pub name: String,
    pub artists: Vec<String>,
    pub album: String,
    pub duration_ms: i32,
    pub isrc: Option<String>,
    pub cover_url: Option<String>,
}

impl TrackInfo {
    pub fn artist(&self) -> String {
        self.artists.join(", ")
    }

    pub fn display(&self) -> String {
        let dur = if self.duration_ms > 0 {
            format!(
                "{:02}:{:02}",
                self.duration_ms / 60_000,
                (self.duration_ms / 1000) % 60
            )
        } else {
            "--:--".to_string()
        };
        format!(
            "{} — {}  [{}] ({})",
            self.name,
            self.artist(),
            self.album,
            dur
        )
    }
}

#[derive(Clone)]
pub struct Spotify {
    session: Session,
}

fn make_cache() -> Result<Cache, SpotifyError> {
    let dir = Config::dir()?;
    Ok(Cache::new(
        Some(&dir),
        None::<&PathBuf>,
        None::<&PathBuf>,
        None,
    )?)
}

fn make_session_config(cfg: &Config) -> SessionConfig {
    let mut sc = SessionConfig::default();
    sc.client_id = cfg.client_id().to_string();
    sc
}

impl Spotify {
    /// Interactive OAuth PKCE sign-in; also saves reusable librespot credentials.
    pub async fn login(cfg: &Config, access_token: Option<String>) -> Result<String, SpotifyError> {
        let cache = make_cache()?;
        let credentials = if let Some(token) = access_token {
            Auth {
                access_token: token,
                refresh_token: String::new(),
                expires_at: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or(Duration::ZERO)
                    .as_secs()
                    + 3600,
            }
        } else {
            let client_id = cfg.client_id().to_string();
            let redirect_uri = cfg.redirect_uri();
            Auth::from_oauth(&spawn_oauth(client_id, redirect_uri).await?)
        };
        save_auth(&credentials)?;
        let session = Session::new(make_session_config(cfg), Some(cache));
        session
            .connect(
                Credentials::with_access_token(credentials.access_token),
                true,
            )
            .await?;
        Ok(session.username())
    }

    pub async fn logout() -> Result<(), SpotifyError> {
        let dir = Config::dir()?;
        for name in ["auth.json", "credentials.json"] {
            let path = dir.join(name);
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    pub async fn connect(cfg: &Config) -> Result<Self, SpotifyError> {
        let cache = make_cache()?;
        let credentials = if let Some(blob) = cache.credentials() {
            // Reusable credentials from a previous librespot session (most reliable).
            blob
        } else if let Some(mut auth) = load_auth()? {
            if auth.needs_refresh() && !auth.refresh_token.is_empty() {
                auth = Auth::from_oauth(
                    &refresh_token(cfg.client_id(), &cfg.redirect_uri(), &auth.refresh_token)
                        .await?,
                );
                save_auth(&auth)?;
            }
            Credentials::with_access_token(auth.access_token)
        } else {
            return Err(SpotifyError::NotLoggedIn);
        };
        let session = Session::new(make_session_config(cfg), Some(cache));
        session.connect(credentials, true).await?;
        Ok(Self { session })
    }

    pub fn username(&self) -> String {
        self.session.username()
    }

    pub async fn search(&self, query: &str) -> Result<Vec<TrackInfo>, SpotifyError> {
        let encoded = query
            .trim()
            .split_whitespace()
            .map(urlencoding::encode)
            .collect::<Vec<_>>()
            .join("+");
        let context = self
            .session
            .spclient()
            .get_context(&format!("spotify:search:{encoded}"))
            .await?;
        let mut tracks = Vec::new();
        for page in &context.pages {
            for ct in &page.tracks {
                if ct.uri().starts_with("spotify:track:") {
                    match self.track_info(ct.uri()).await {
                        Ok(info) => tracks.push(info),
                        Err(e) => log::warn!("skipping {}: {e}", ct.uri()),
                    }
                }
            }
        }
        Ok(tracks)
    }

    pub async fn playlists(&self) -> Result<Vec<(String, String)>, SpotifyError> {
        let user = self.session.username();
        let endpoint = format!(
            "/playlist/v2/user/{user}/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from=0&length=200"
        );
        let res = self
            .session
            .spclient()
            .request_as_json(&http::Method::GET, &endpoint, None, None)
            .await?;
        log::debug!("rootlist json: {} bytes", res.len());
        let json: serde_json::Value = if res.iter().all(|b| b.is_ascii_whitespace()) {
            serde_json::json!({ "items": [] })
        } else {
            serde_json::from_slice(&res)?
        };
        let mut out = Vec::new();
        let mut has_liked = false;
        let contents = json.get("contents").unwrap_or(&json);
        let items = contents.get("items").and_then(|v| v.as_array());
        let metas = contents.get("metaItems").and_then(|v| v.as_array());
        if let Some(items) = items {
            for (i, item) in items.iter().enumerate() {
                let Some(uri) = item.get("uri").and_then(|v| v.as_str()) else {
                    continue;
                };
                let name = metas
                    .and_then(|m| m.get(i))
                    .and_then(|m| m.get("attributes"))
                    .and_then(|a| a.get("name"))
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("name").and_then(|v| v.as_str()))
                    .unwrap_or("Untitled");
                if uri.starts_with("spotify:playlist:") || uri.ends_with(":collection") {
                    if uri.ends_with(":collection") {
                        has_liked = true;
                    }
                    out.push((name.to_string(), uri.to_string()));
                }
            }
        }
        if !has_liked {
            out.insert(
                0,
                (
                    "Liked Songs".to_string(),
                    format!("spotify:user:{}:collection", self.session.username()),
                ),
            );
        }
        Ok(out)
    }

    /// Resolve a playlist URI/name (or Liked Songs) into track metadata.
    pub async fn playlist_tracks(
        &self,
        uri_or_name: &str,
    ) -> Result<Vec<TrackInfo>, SpotifyError> {
        let uri = if uri_or_name.starts_with("spotify:") {
            uri_or_name.to_string()
        } else {
            let lower = uri_or_name.to_lowercase();
            self.playlists()
                .await?
                .into_iter()
                .find(|(name, _)| name.to_lowercase() == lower)
                .map(|(_, uri)| uri)
                .ok_or_else(|| {
                    SpotifyError::InvalidUri(format!("playlist not found: {uri_or_name}"))
                })?
        };

        // Liked Songs / collections are resolved through context-resolve, then
        // enriched with full track metadata (context pages only contain URIs).
        if uri.ends_with(":collection") {
            let context = self.session.spclient().get_context(&uri).await?;
            let mut tracks = Vec::new();
            for page in &context.pages {
                for ct in &page.tracks {
                    if ct.uri().starts_with("spotify:track:") {
                        match self.track_info(ct.uri()).await {
                            Ok(info) => tracks.push(info),
                            Err(e) => log::warn!("skipping {}: {e}", ct.uri()),
                        }
                    }
                }
            }
            return Ok(tracks);
        }

        let parsed = SpotifyUri::from_uri(&uri)
            .map_err(|_| SpotifyError::InvalidUri(uri.clone()))?;
        let SpotifyUri::Playlist { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!(
                "expected a spotify:playlist:... URI, got {uri}"
            )));
        };
        let playlist = Playlist::get(&self.session, &parsed).await?;
        let mut tracks = Vec::new();
        for track_uri in playlist.tracks() {
            if matches!(track_uri, SpotifyUri::Track { .. }) {
                tracks.push(self.track_info(&track_uri.to_uri()?).await?);
            }
        }
        Ok(tracks)
    }

    pub async fn track_info(&self, uri: &str) -> Result<TrackInfo, SpotifyError> {
        let parsed =
            SpotifyUri::from_uri(uri).map_err(|_| SpotifyError::InvalidUri(uri.to_string()))?;
        let SpotifyUri::Track { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!(
                "expected a spotify:track:... URI, got {uri}"
            )));
        };
        let track = Track::get(&self.session, &parsed).await?;
        let isrc = track
            .external_ids
            .iter()
            .find(|e| e.external_type.eq_ignore_ascii_case("isrc"))
            .map(|e| e.id.clone());
        let cover_url = track
            .album
            .covers
            .first()
            .and_then(|img| img.id.to_base16().ok())
            .map(|hex| format!("https://i.scdn.co/image/{hex}"));
        Ok(TrackInfo {
            uri: parsed.to_uri()?,
            name: track.name,
            artists: track.artists.iter().map(|a| a.name.clone()).collect(),
            album: track.album.name,
            duration_ms: track.duration,
            isrc,
            cover_url,
        })
    }
}

async fn spawn_oauth(client_id: String, redirect_uri: String) -> Result<OAuthToken, SpotifyError> {
    Ok(tokio::task::spawn_blocking(move || {
        OAuthClientBuilder::new(&client_id, &redirect_uri, OAUTH_SCOPES.to_vec())
            .open_in_browser()
            .build()?
            .get_access_token()
    })
    .await??)
}

async fn refresh_token(
    client_id: &str,
    redirect_uri: &str,
    refresh: &str,
) -> Result<OAuthToken, SpotifyError> {
    let client_id = client_id.to_string();
    let redirect_uri = redirect_uri.to_string();
    let refresh = refresh.to_string();
    Ok(tokio::task::spawn_blocking(move || {
        OAuthClientBuilder::new(&client_id, &redirect_uri, OAUTH_SCOPES.to_vec())
            .build()?
            .refresh_token(&refresh)
    })
    .await??)
}
