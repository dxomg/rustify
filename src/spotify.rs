use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use librespot_core::{
    authentication::Credentials, cache::Cache, config::SessionConfig, session::Session,
    spotify_uri::SpotifyUri,
};
use librespot_metadata::{Album, Artist, Metadata, Playlist, Track};
use librespot_oauth::{OAuthClientBuilder, OAuthError, OAuthToken};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use thiserror::Error;

use crate::{cache, config::{Config, ConfigError}};

const WEB_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const WEB_APP_VERSION: &str = "1.2.88.248.g539a4816";
const LIBRARY_HASH: &str = "a3c1ff58e6a36fec5fe1e3a193dc95d9071d96b9ba53c5ba9c1494fb1ee73915";
const PLAYLIST_EDIT_HASH: &str = "47c69e71df79e3c80e4af7e7a9a727d82565bb20ae20dc820d6bc6f94def482d";

fn cfg_client_id() -> String {
    Config::load().map(|c| c.client_id().to_string()).unwrap_or_else(|_| crate::config::DEFAULT_CLIENT_ID.to_string())
}

fn cfg_redirect_uri() -> String {
    Config::load().map(|c| c.redirect_uri()).unwrap_or_else(|_| format!("http://127.0.0.1:{}/login", crate::config::DEFAULT_OAUTH_PORT))
}

const OAUTH_SCOPES: &[&str] = &[
    "streaming",
    "user-read-private",
    "user-read-email",
    "playlist-read-private",
    "playlist-read-collaborative",
    "user-library-read",
    "user-library-modify",
    "playlist-modify-private",
    "playlist-modify-public",
    "user-follow-read",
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
    #[error("Spotify write permissions missing — run `rustify login` again to grant playlist/library access")]
    InsufficientScope,
    #[error("Spotify API error ({0}): {1}")]
    Api(u16, String),
    #[error("Spotify request failed: {0}")]
    Http(#[from] reqwest::Error),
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

/// Mixed results from a Spotify search: songs, artists, and playlists.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SearchResults {
    pub tracks: Vec<TrackInfo>,
    pub artists: Vec<(String, String)>,   // (name, uri)
    pub playlists: Vec<(String, String)>, // (name, uri)
}

impl SearchResults {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty() && self.artists.is_empty() && self.playlists.is_empty()
    }
}

/// Parse a pathfinder `searchV2` GraphQL response into mixed results.
fn parse_search_results(json: &serde_json::Value) -> SearchResults {
    let mut out = SearchResults::default();
    let search = json.pointer("/data/searchV2").unwrap_or(&serde_json::Value::Null);
    let mut push = |data: &serde_json::Value| {
        let kind = data.get("__typename").and_then(|v| v.as_str()).unwrap_or("");
        let uri = data.get("uri").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "Track" if uri.starts_with("spotify:track:") => {
                if out.tracks.iter().any(|t| t.uri == uri) {
                    return;
                }
                let artists = data
                    .pointer("/artists/items")
                    .and_then(|v| v.as_array())
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|a| {
                                Some((
                                    a.pointer("/profile/name")?.as_str()?.to_string(),
                                    a.get("uri")?.as_str()?.to_string(),
                                ))
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let (name, artist_uris) = {
                    let mut names = Vec::with_capacity(artists.len());
                    let mut uris = Vec::with_capacity(artists.len());
                    for (n, u) in artists {
                        names.push(n);
                        uris.push(u);
                    }
                    (names.join(", "), uris)
                };
                let album = data
                    .pointer("/albumOfTrack/name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let album_uri = data
                    .pointer("/albumOfTrack/uri")
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                let cover_url = data
                    .pointer("/albumOfTrack/coverArt/sources")
                    .and_then(|v| v.as_array())
                    .and_then(|s| s.first())
                    .and_then(|s| s.get("url"))
                    .and_then(|u| u.as_str())
                    .map(str::to_string);
                let duration_ms = data
                    .pointer("/duration/totalMilliseconds")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0) as i32;
                out.tracks.push(TrackInfo {
                    uri: uri.to_string(),
                    name: data
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    artists: if name.is_empty() { vec![] } else { vec![name] },
                    artist_uris,
                    album,
                    album_uri,
                    duration_ms,
                    isrc: None,
                    cover_url,
                });
            }
            "Artist" if uri.starts_with("spotify:artist:") => {
                let name = data
                    .pointer("/profile/name")
                    .or_else(|| data.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !name.is_empty() && !out.artists.iter().any(|(_, u)| u == uri) {
                    out.artists.push((name.to_string(), uri.to_string()));
                }
            }
            "Playlist" if uri.starts_with("spotify:playlist:") => {
                let name = data
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Playlist");
                if !out.playlists.iter().any(|(_, u)| u == uri) {
                    out.playlists.push((name.to_string(), uri.to_string()));
                }
            }
            _ => {}
        }
    };
    // `topResultsV2` holds mixed top hits; the per-type pages hold full lists.
    for hit in search
        .pointer("/topResultsV2/itemsV2")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        if let Some(data) = hit.pointer("/item/data") {
            push(data);
        }
    }
    for page in ["tracksV2", "artists", "playlists"] {
        for item in search
            .pointer(&format!("/{page}/items"))
            .and_then(|v| v.as_array())
            .into_iter()
            .flatten()
        {
            let data = item
                .pointer("/item/data")
                .or_else(|| item.get("data"))
                .or_else(|| item.get("item"));
            if let Some(data) = data {
                push(data);
            }
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackInfo {
    pub uri: String,
    pub name: String,
    pub artists: Vec<String>,
    #[serde(default)]
    pub artist_uris: Vec<String>,
    pub album: String,
    #[serde(default)]
    pub album_uri: Option<String>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtistView {
    pub name: String,
    pub top_tracks: Vec<TrackInfo>,
    /// (name, uri) pairs for albums and singles.
    pub albums: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryItem {
    pub name: String,
    pub uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoverySection {
    pub title: String,
    pub items: Vec<DiscoveryItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Discovery {
    pub greeting: String,
    pub sections: Vec<DiscoverySection>,
    pub items: Vec<DiscoveryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AlbumView {
    pub name: String,
    pub artist: String,
    pub year: String,
    pub tracks: Vec<TrackInfo>,
}

struct SpotifyInner {
    session: tokio::sync::RwLock<Session>,
    cfg: Config,
    username: String,
}

#[derive(Clone)]
pub struct Spotify {
    inner: Arc<SpotifyInner>,
    api_client: reqwest::Client,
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

    /// Obtain reusable librespot credentials from the cache or OAuth auth file.
    async fn credentials(cfg: &Config, cache: &Cache) -> Result<Credentials, SpotifyError> {
        if let Some(blob) = cache.credentials() {
            // Reusable credentials from a previous librespot session (most reliable).
            return Ok(blob);
        }
        if let Some(mut auth) = load_auth()? {
            if auth.needs_refresh() && !auth.refresh_token.is_empty() {
                auth = Auth::from_oauth(
                    &refresh_token(cfg.client_id(), &cfg.redirect_uri(), &auth.refresh_token)
                        .await?,
                );
                save_auth(&auth)?;
            }
            return Ok(Credentials::with_access_token(auth.access_token));
        }
        Err(SpotifyError::NotLoggedIn)
    }

    pub async fn connect(cfg: &Config) -> Result<Self, SpotifyError> {
        let cache = make_cache()?;
        let credentials = Self::credentials(cfg, &cache).await?;
        let session = Session::new(make_session_config(cfg), Some(cache));
        session.connect(credentials, true).await?;
        let username = session.username();
        Ok(Self {
            inner: Arc::new(SpotifyInner {
                session: tokio::sync::RwLock::new(session),
                cfg: cfg.clone(),
                username,
            }),
            api_client: reqwest::Client::new(),
        })
    }

    /// Fetch through the persistent metadata cache (with stale fallback).
    async fn cached<T, F, Fut>(&self, key: &str, fetch: F) -> Result<T, SpotifyError>
    where
        T: Serialize + DeserializeOwned,
        F: FnOnce(Spotify) -> Fut,
        Fut: std::future::Future<Output = Result<T, SpotifyError>>,
    {
        let ttl = self.inner.cfg.cache.meta_ttl_hours.saturating_mul(3600);
        if ttl > 0 {
            if let Some(v) = cache::meta().get::<T>(key, ttl) {
                return Ok(v);
            }
        }
        match fetch(self.clone()).await {
            Ok(v) => {
                if ttl > 0 {
                    cache::meta().set(key, &v);
                }
                Ok(v)
            }
            Err(e) => {
                if let Some(v) = cache::meta().get_stale::<T>(key) {
                    log::warn!("using stale metadata cache for {key}: {e}");
                    return Ok(v);
                }
                Err(e)
            }
        }
    }

    /// Return a live session, transparently reconnecting if librespot closed
    /// the connection (`Connection to server closed.` / `session.shutdown()`).
    async fn session(&self) -> Result<tokio::sync::RwLockReadGuard<'_, Session>, SpotifyError> {
        {
            let guard = self.inner.session.read().await;
            if !guard.is_invalid() {
                return Ok(guard);
            }
        }
        self.reconnect().await?;
        Ok(self.inner.session.read().await)
    }

    /// Force a fresh connection using cached/OAuth credentials.
    pub async fn reconnect(&self) -> Result<(), SpotifyError> {
        let mut guard = self.inner.session.write().await;
        if !guard.is_invalid() {
            return Ok(());
        }
        log::info!("Spotify session closed; reconnecting…");
        let cfg = &self.inner.cfg;
        let cache = make_cache()?;
        let credentials = Self::credentials(cfg, &cache).await?;
        let session = Session::new(make_session_config(cfg), Some(cache));
        session.connect(credentials, true).await?;
        *guard = session;
        log::info!("Spotify session reconnected");
        Ok(())
    }

    pub fn username(&self) -> String {
        self.inner.username.clone()
    }

    pub async fn search(&self, query: &str) -> Result<Vec<TrackInfo>, SpotifyError> {
        Ok(self.search_all(query).await?.tracks)
    }

    /// Mixed search (songs, artists, playlists) via the web player's pathfinder
    /// GraphQL `searchSuggestions` operation, with fallback to context-resolve.
    pub async fn search_all(&self, query: &str) -> Result<SearchResults, SpotifyError> {
        let key = format!("search_all:{}", query.trim().to_ascii_lowercase());
        let query = query.to_string();
        self.cached(&key, |sp| async move { sp.search_all_uncached(&query).await })
            .await
    }

    async fn search_all_uncached(&self, query: &str) -> Result<SearchResults, SpotifyError> {
        // Persisted query hash used by Spotify's web player for search suggestions.
        let res = self
            .graph_call(
                "searchSuggestions",
                "556f5a15b2fdd3a7113ffd377ad9805e38a3a27b8bb1ca7d6d76bad54aa8ee12",
                serde_json::json!({
                    "query": query.trim(),
                    "limit": 30,
                    "numberOfTopResults": 30,
                    "offset": 0,
                    "includeAuthors": false,
                    "includeAlbumPreReleases": false,
                    "includeEpisodeContentRatingsV2": false
                }),
            )
            .await;
        let mut results = match res {
            Ok(json) => {
                let parsed = parse_search_results(&json);
                if !parsed.is_empty() {
                    return Ok(parsed);
                }
                log::debug!("pathfinder search returned no results; trying context resolve");
                parsed
            }
            Err(e) => {
                log::warn!("pathfinder search failed ({e}); trying context resolve");
                SearchResults::default()
            }
        };
        // Fallback: `spotify:search:` context returns songs only.
        results.tracks = self.search_uncached(query).await.unwrap_or_default();
        Ok(results)
    }

    async fn search_uncached(&self, query: &str) -> Result<Vec<TrackInfo>, SpotifyError> {
        let encoded = query
            .trim()
            .split_whitespace()
            .map(urlencoding::encode)
            .collect::<Vec<_>>()
            .join("+");
        let context = self
            .session()
            .await?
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
        let key = format!("playlists:{}", self.username());
        let user = self.username();
        self.cached(&key, |sp| async move {
            let user = user;
            sp.playlists_uncached(&user).await
        })
        .await
    }

    async fn playlists_uncached(&self, user: &str) -> Result<Vec<(String, String)>, SpotifyError> {
        let endpoint = format!(
            "/playlist/v2/user/{user}/rootlist?decorate=revision,attributes,length,owner,capabilities,status_code&from=0&length=200"
        );
        let res = self
            .session()
            .await?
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
                    format!("spotify:user:{}:collection", self.username()),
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

        let key = format!("playlist_tracks:{uri}");
        let uri_for_cache = uri.clone();
        self.cached(&key, |sp| async move {
            sp.playlist_tracks_uncached(&uri_for_cache).await
        })
        .await
    }

    async fn playlist_tracks_uncached(&self, uri: &str) -> Result<Vec<TrackInfo>, SpotifyError> {
        // Liked Songs / collections are resolved through context-resolve, then
        // enriched with full track metadata (context pages only contain URIs).
        if uri.ends_with(":collection") {
            let context = self.session().await?.spclient().get_context(&uri).await?;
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
            .map_err(|_| SpotifyError::InvalidUri(uri.to_string()))?;
        let SpotifyUri::Playlist { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!(
                "expected a spotify:playlist:... URI, got {uri}"
            )));
        };
        let session = self.session().await?;
        let playlist = Playlist::get(&session, &parsed).await?;
        let mut tracks = Vec::new();
        for track_uri in playlist.tracks() {
            if matches!(track_uri, SpotifyUri::Track { .. }) {
                tracks.push(self.track_info(&track_uri.to_uri()?).await?);
            }
        }
        Ok(tracks)
    }

    pub async fn track_info(&self, uri: &str) -> Result<TrackInfo, SpotifyError> {
        let key = format!("track:{uri}");
        let uri_owned = uri.to_string();
        self.cached(&key, |sp| async move { sp.track_info_uncached(&uri_owned).await })
            .await
    }

    async fn track_info_uncached(&self, uri: &str) -> Result<TrackInfo, SpotifyError> {
        let parsed =
            SpotifyUri::from_uri(uri).map_err(|_| SpotifyError::InvalidUri(uri.to_string()))?;
        let SpotifyUri::Track { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!(
                "expected a spotify:track:... URI, got {uri}"
            )));
        };
        let session = self.session().await?;
        let track = Track::get(&session, &parsed).await?;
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
            artist_uris: track.artists.iter().filter_map(|a| a.id.to_uri().ok()).collect(),
            album: track.album.name,
            album_uri: track.album.id.to_uri().ok(),
            duration_ms: track.duration,
            isrc,
            cover_url,
        })
    }

    /// Resolve a `context-resolve` URI (search, collection, radio) into full
    /// track metadata.
    async fn context_tracks(&self, uri: &str) -> Result<Vec<TrackInfo>, SpotifyError> {
        let context = self.session().await?.spclient().get_context(uri).await?;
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

    /// Spotify's song radio for a track (recommendations seeded by that track).
    pub async fn track_radio(&self, track: &TrackInfo) -> Result<Vec<TrackInfo>, SpotifyError> {
        let id = track.uri.rsplit(':').next().unwrap_or("");
        let uri = format!("spotify:radio:track:{id}");
        let key = format!("radio:{id}");
        self.cached(&key, |sp| async move { sp.context_tracks(&uri).await })
            .await
    }

    /// Artist overview: top tracks plus album/single titles.
    pub async fn artist_view(&self, uri: &str) -> Result<ArtistView, SpotifyError> {
        let key = format!("artist:{uri}");
        let uri_owned = uri.to_string();
        self.cached(&key, |sp| async move { sp.artist_view_uncached(&uri_owned).await })
            .await
    }

    async fn artist_view_uncached(&self, uri: &str) -> Result<ArtistView, SpotifyError> {
        let parsed = SpotifyUri::from_uri(uri).map_err(|_| SpotifyError::InvalidUri(uri.into()))?;
        let SpotifyUri::Artist { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!("expected artist URI, got {uri}")));
        };
        let session = self.session().await?;
        let artist = Artist::get(&session, &parsed).await?;
        let top_uris = artist
            .top_tracks
            .0
            .first()
            .map(|t| t.tracks.0.clone())
            .unwrap_or_default();
        let mut top_tracks = Vec::new();
        for u in top_uris.iter().take(20) {
            if let Ok(uri) = u.to_uri() {
                if let Ok(info) = self.track_info(&uri).await {
                    top_tracks.push(info);
                }
            }
        }
        let mut albums = Vec::new();
        for group in artist
            .albums
            .current_releases()
            .chain(artist.singles.current_releases())
            .take(30)
        {
            let Ok(uri) = group.to_uri() else { continue };
            let name = match Album::get(&session, group).await {
                Ok(a) => a.name,
                Err(_) => uri.clone(),
            };
            albums.push((name, uri));
        }
        Ok(ArtistView {
            name: artist.name,
            top_tracks,
            albums,
        })
    }

    /// Album overview with full track metadata.
    pub async fn album_view(&self, uri: &str) -> Result<AlbumView, SpotifyError> {
        let key = format!("album:{uri}");
        let uri_owned = uri.to_string();
        self.cached(&key, |sp| async move { sp.album_view_uncached(&uri_owned).await })
            .await
    }

    async fn album_view_uncached(&self, uri: &str) -> Result<AlbumView, SpotifyError> {
        let parsed = SpotifyUri::from_uri(uri).map_err(|_| SpotifyError::InvalidUri(uri.into()))?;
        let SpotifyUri::Album { .. } = &parsed else {
            return Err(SpotifyError::InvalidUri(format!("expected album URI, got {uri}")));
        };
        let session = self.session().await?;
        let album = Album::get(&session, &parsed).await?;
        let mut tracks = Vec::new();
        for u in album.tracks() {
            if let Ok(uri) = u.to_uri() {
                match self.track_info(&uri).await {
                    Ok(info) => tracks.push(info),
                    Err(e) => log::warn!("skipping {}: {e}", uri),
                }
            }
        }
        let year = if album.date.year() > 0 {
            album.date.year().to_string()
        } else {
            String::new()
        };
        let artist = album
            .artists
            .0
            .first()
            .map(|a| a.name.clone())
            .unwrap_or_default();
        Ok(AlbumView {
            name: album.name,
            artist,
            year,
            tracks,
        })
    }

    /// Spotify's "For You" home sections (Made For You / Daily Mixes,
    /// Your top mixes, Release Radar, stations, recommendations).
    pub async fn home_feed(&self) -> Result<Discovery, SpotifyError> {
        let v = self
            .graph_call(
                "home",
                "3357ffed7961629ba92b4e0a41514e4d5004a14355c964c23ce442205c9e44a1",
                serde_json::json!({ "timeZone": "UTC", "sp_t": "", "facet": "music-chip" }),
            )
            .await?;
        let greeting = v
            .pointer("/data/home/greeting/transformedLabel")
            .and_then(|s| s.as_str())
            .unwrap_or("Good evening")
            .to_string();
        let mut sections = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(raw) = v.pointer("/data/home/sectionContainer/sections/items").and_then(|x| x.as_array()) {
            for s in raw {
                let title = s
                    .pointer("/data/title/transformedLabel")
                    .or_else(|| s.pointer("/data/subtitle/transformedLabel"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("Made for you")
                    .to_string();
                let items: Vec<DiscoveryItem> = s
                    .pointer("/sectionItems/items")
                    .and_then(|x| x.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|it| {
                                let uri = it.get("uri")?.as_str()?.to_string();
                                if !(uri.starts_with("spotify:playlist:")
                                    || uri.starts_with("spotify:album:")
                                    || uri.starts_with("spotify:artist:"))
                                {
                                    return None;
                                }
                                let d = it.pointer("/content/data");
                                let name = d
                                    .and_then(|d| d.get("name"))
                                    .or_else(|| d.and_then(|d| d.pointer("/profile/name")))
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("Untitled")
                                    .to_string();
                                if !seen.insert(uri.clone()) {
                                    return None;
                                }
                                Some(DiscoveryItem { name, uri })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !items.is_empty() {
                    sections.push(DiscoverySection { title, items });
                }
            }
        }
        let items = sections
            .iter()
            .flat_map(|s| s.items.iter().cloned())
            .collect();
        Ok(Discovery {
            greeting,
            sections,
            items,
        })
    }

    /// Call Spotify's pathfinder GraphQL mutation endpoint (used by the web
    /// player) with the session's client-token; avoids `api.spotify.com` 429s.
    async fn graph_call(
        &self,
        operation: &str,
        hash: &str,
        variables: serde_json::Value,
    ) -> Result<serde_json::Value, SpotifyError> {
        let session = self.session().await?;
        let client_token = session
            .spclient()
            .client_token()
            .await
            .map_err(|e| SpotifyError::Api(0, format!("client-token: {e}")))?;
        let mut auth = load_auth()?.ok_or(SpotifyError::NotLoggedIn)?;
        if auth.needs_refresh() && !auth.refresh_token.is_empty() {
            auth = Auth::from_oauth(
                &refresh_token(&cfg_client_id(), &cfg_redirect_uri(), &auth.refresh_token).await?,
            );
            save_auth(&auth)?;
        }
        let body = serde_json::json!({
            "operationName": operation,
            "variables": variables,
            "extensions": { "persistedQuery": { "version": 1, "sha256Hash": hash } }
        });
        let res = self
            .api_client
            .post("https://api-partner.spotify.com/pathfinder/v2/query")
            .bearer_auth(&auth.access_token)
            .header("client-token", client_token)
            .header("Content-Type", "application/json")
            .header("Origin", "https://open.spotify.com")
            .header("Referer", "https://open.spotify.com/")
            .header("User-Agent", WEB_USER_AGENT)
            .header("App-Platform", "WebPlayer")
            .header("spotify-app-version", WEB_APP_VERSION)
            .json(&body)
            .send()
            .await?;
        let status = res.status();
        let text = res.text().await?;
        if !status.is_success() {
            return Err(SpotifyError::Api(status.as_u16(), text));
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
            if let Some(errors) = v.get("errors").and_then(|e| e.as_array()) {
                if !errors.is_empty() {
                    return Err(SpotifyError::Api(
                        400,
                        serde_json::to_string(errors).unwrap_or_else(|_| "graph errors".into()),
                    ));
                }
            }
            return Ok(v);
        }
        Ok(serde_json::json!({}))
    }

    /// POST JSON to librespot's spclient (automatically attaches login5 Bearer
    /// token and client-token).
    async fn spclient_mutate(
        &self,
        endpoint: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, SpotifyError> {
        let session = self.session().await?;
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            http::header::ORIGIN,
            http::HeaderValue::from_static("https://open.spotify.com"),
        );
        headers.insert(
            http::header::USER_AGENT,
            http::HeaderValue::from_static(WEB_USER_AGENT),
        );
        let res = session
            .spclient()
            .request_as_json(
                &http::Method::POST,
                endpoint,
                Some(headers),
                Some(&body.to_string()),
            )
            .await?;
        if res.iter().all(|b| b.is_ascii_whitespace()) {
            return Ok(serde_json::json!({}));
        }
        Ok(serde_json::from_slice(&res)?)
    }

    fn playlist_id(uri: &str) -> Result<&str, SpotifyError> {
        uri.strip_prefix("spotify:playlist:")
            .ok_or_else(|| SpotifyError::InvalidUri(format!("not a playlist URI: {uri}")))
    }

    /// Batch lookup of Liked Songs status via pathfinder `areEntitiesInLibrary`.
    pub async fn liked_status(
        &self,
        track_uris: &[String],
    ) -> Result<(Vec<String>, Vec<bool>), SpotifyError> {
        let uris = track_uris.iter().take(50).cloned().collect::<Vec<_>>();
        if uris.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let v = self
            .graph_call(
                "areEntitiesInLibrary",
                "6ec3f767111e1f88a68058560f961161679d2cd4805ff3b8cb4b25c83ccbd6e0",
                serde_json::json!({ "uris": uris }),
            )
            .await?;
        let lookup = v.pointer("/data/lookup").and_then(|x| x.as_array());
        let flags = uris
            .iter()
            .enumerate()
            .map(|(i, uri)| {
                // Entries are returned in request order; some responses also
                // carry a `uri` field, so prefer matching that when present.
                let entry = lookup.and_then(|l| {
                    l.iter()
                        .find(|e| e.get("uri").and_then(|u| u.as_str()) == Some(uri.as_str()))
                        .or_else(|| l.get(i))
                });
                entry
                    .and_then(|e| {
                        e.get("saved")
                            .or_else(|| e.pointer("/data/saved"))
                            .and_then(|s| s.as_bool())
                    })
                    .unwrap_or(false)
            })
            .collect();
        Ok((uris, flags))
    }

    /// Like or unlike one or more tracks via Spotify's pathfinder library mutation.
    pub async fn set_liked(&self, track_uris: &[String], liked: bool) -> Result<(), SpotifyError> {
        if track_uris.is_empty() {
            return Ok(());
        }
        let op = if liked { "addToLibrary" } else { "removeFromLibrary" };
        self.graph_call(op, LIBRARY_HASH, serde_json::json!({ "uris": track_uris }))
            .await?;
        cache::meta().invalidate(Some("playlist_tracks:spotify:user:"));
        Ok(())
    }

    fn name_desc_op(name: &str) -> serde_json::Value {
        serde_json::json!({
            "kind": 6,
            "updateListAttributes": {
                "newAttributes": {
                    "values": {
                        "name": name,
                        "description": "",
                        "formatAttributes": [],
                        "pictureSize": []
                    },
                    "noValue": []
                }
            }
        })
    }

    /// Create a new playlist via spclient `/playlist/v2/playlist`.
    pub async fn create_playlist(
        &self,
        name: &str,
        _public: bool,
    ) -> Result<(String, String), SpotifyError> {
        let v = self
            .spclient_mutate(
                "/playlist/v2/playlist",
                serde_json::json!({ "ops": [Self::name_desc_op(name)] }),
            )
            .await?;
        let uri = v
            .get("uri")
            .and_then(|s| s.as_str())
            .ok_or_else(|| SpotifyError::Api(200, format!("create playlist returned no uri: {v}")))?;
        let user = self.username();
        self.spclient_mutate(
            &format!("/playlist/v2/user/{user}/rootlist/changes"),
            serde_json::json!({
                "deltas": [{
                    "ops": [{
                        "kind": 2,
                        "add": {
                            "items": [{
                                "uri": uri,
                                "attributes": {
                                    "timestamp": crate::cache::now_secs() * 1000,
                                    "formatAttributes": [],
                                    "availableSignals": []
                                }
                            }],
                            "addFirst": true
                        }
                    }],
                    "info": { "source": { "client": 5 } }
                }]
            }),
        )
        .await?;
        cache::meta().invalidate(Some("playlists:"));
        Ok((name.to_string(), uri.to_string()))
    }

    pub async fn rename_playlist(&self, playlist_uri: &str, name: &str) -> Result<(), SpotifyError> {
        Self::playlist_id(playlist_uri)?;
        let bare = Self::playlist_id(playlist_uri)?;
        self.spclient_mutate(
            &format!("/playlist/v2/playlist/{bare}/changes"),
            serde_json::json!({
                "deltas": [{
                    "ops": [Self::name_desc_op(name)],
                    "info": { "source": { "client": 5 } }
                }]
            }),
        )
        .await?;
        cache::meta().invalidate(Some("playlists:"));
        Ok(())
    }

    /// Unfollow/delete a user-owned playlist via spclient rootlist changes.
    pub async fn delete_playlist(&self, playlist_uri: &str) -> Result<(), SpotifyError> {
        Self::playlist_id(playlist_uri)?;
        let user = self.username();
        self.spclient_mutate(
            &format!("/playlist/v2/user/{user}/rootlist/changes"),
            serde_json::json!({
                "deltas": [{
                    "ops": [{
                        "kind": 3,
                        "rem": {
                            "items": [{ "uri": playlist_uri }],
                            "itemsAsKey": true
                        }
                    }],
                    "info": { "source": { "client": 5 } }
                }]
            }),
        )
        .await?;
        cache::meta().invalidate(Some("playlists:"));
        Ok(())
    }

    pub async fn add_to_playlist(
        &self,
        playlist_uri: &str,
        track_uris: &[String],
    ) -> Result<(), SpotifyError> {
        Self::playlist_id(playlist_uri)?;
        self.graph_call(
            "addToPlaylist",
            PLAYLIST_EDIT_HASH,
            serde_json::json!({
                "playlistUri": playlist_uri,
                "uris": track_uris,
                "newPosition": { "moveType": "BOTTOM_OF_PLAYLIST" }
            }),
        )
        .await?;
        cache::meta().invalidate(Some(&format!("playlist_tracks:{playlist_uri}")));
        Ok(())
    }

    /// Fetch track URI -> playlist item UID using spclient playlist v2 protobuf.
    async fn playlist_item_uids(&self, playlist_uri: &str) -> Result<HashMap<String, String>, SpotifyError> {
        let bare = Self::playlist_id(playlist_uri)?;
        let session = self.session().await?;
        let client_token = session
            .spclient()
            .client_token()
            .await
            .map_err(|e| SpotifyError::Api(0, format!("client-token: {e}")))?;
        let mut auth = load_auth()?.ok_or(SpotifyError::NotLoggedIn)?;
        if auth.needs_refresh() && !auth.refresh_token.is_empty() {
            auth = Auth::from_oauth(
                &refresh_token(&cfg_client_id(), &cfg_redirect_uri(), &auth.refresh_token).await?,
            );
            save_auth(&auth)?;
        }
        use protobuf::Message;
        let mut last_status = None;
        // A just-created playlist can take several seconds to become visible
        // to spclient's playlist/v2 read replica.
        for attempt in 0..12 {
            let res = self
                .api_client
                .get(format!("https://spclient.wg.spotify.com/playlist/v2/playlist/{bare}"))
                .bearer_auth(&auth.access_token)
                .header("client-token", client_token.clone())
                .header("Origin", "https://open.spotify.com")
                .header("User-Agent", WEB_USER_AGENT)
                .send()
                .await?;
            if res.status().is_success() {
                let c = librespot_protocol::playlist4_external::SelectedListContent::parse_from_bytes(
                    &res.bytes().await?,
                )
                .map_err(|e| SpotifyError::Api(0, format!("playlist protobuf: {e}")))?;
                let map: HashMap<String, String> = c
                    .contents
                    .into_option()
                    .map(|items| {
                        items
                            .items
                            .into_iter()
                            .filter_map(|item| {
                                let attrs = item.attributes.into_option()?;
                                Some((item.uri?, bytes_to_base62(attrs.item_id?)))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if !map.is_empty() || attempt == 11 {
                    return Ok(map);
                }
            } else {
                last_status = Some(res.status().as_u16());
            }
            if attempt < 11 {
                tokio::time::sleep(Duration::from_millis(500 + 100 * attempt.min(5) as u64)).await;
            }
        }
        Err(SpotifyError::Api(last_status.unwrap_or(500), "playlist get".into()))
    }

    pub async fn remove_from_playlist(
        &self,
        playlist_uri: &str,
        track_uris: &[String],
    ) -> Result<(), SpotifyError> {
        let uid_for = self.playlist_item_uids(playlist_uri).await?;
        let uids: Vec<String> = track_uris
            .iter()
            .filter_map(|u| uid_for.get(u.as_str()).cloned())
            .collect();
        if uids.is_empty() {
            return Err(SpotifyError::InvalidUri(
                "track not found in playlist (cannot remove)".into(),
            ));
        }
        self.graph_call(
            "removeFromPlaylist",
            PLAYLIST_EDIT_HASH,
            serde_json::json!({ "playlistUri": playlist_uri, "uids": uids }),
        )
        .await?;
        cache::meta().invalidate(Some(&format!("playlist_tracks:{playlist_uri}")));
        Ok(())
    }

    const LIBRARY_V3_HASH: &str =
        "866c12e82c0edea47a0b9e8f91f35602b6e6ce75740a6da2c790c0003a70fcd1";

    /// Fetch one library shelf via pathfinder (no `api.spotify.com` 429s).
    async fn library_v3(&self, filter: &str) -> Result<Vec<serde_json::Value>, SpotifyError> {
        let v = self
            .graph_call(
                "libraryV3",
                Self::LIBRARY_V3_HASH,
                serde_json::json!({
                    "filters": [filter],
                    "order": "Recents",
                    "textFilter": "",
                    "features": ["LIKED_SONGS", "YOUR_EPISODES_V2", "PRERELEASES", "EVENTS"],
                    "limit": 50,
                    "offset": 0,
                    "flatten": true,
                    "expandedFolders": [],
                    "folderUri": null,
                    "includeFoldersWhenFlattening": false,
                }),
            )
            .await?;
        Ok(v.pointer("/data/me/libraryV3/items")
            .and_then(|x| x.as_array())
            .map(|a| a.iter().filter_map(|it| it.get("item").cloned()).collect())
            .unwrap_or_default())
    }

    /// Followed artists as (name, uri) pairs via pathfinder `libraryV3`.
    pub async fn followed_artists(&self) -> Result<Vec<(String, String)>, SpotifyError> {
        self.cached("followed_artists", |sp| async move { sp.followed_artists_uncached().await })
            .await
    }

    async fn followed_artists_uncached(&self) -> Result<Vec<(String, String)>, SpotifyError> {
        Ok(self
            .library_v3("Artists")
            .await?
            .into_iter()
            .filter_map(|item| {
                let data = item.get("data")?;
                let name = data
                    .pointer("/profile/name")
                    .or_else(|| data.get("name"))
                    .and_then(|n| n.as_str())?;
                let uri = item
                    .get("_uri")
                    .or_else(|| data.get("uri"))
                    .and_then(|u| u.as_str())?;
                Some((name.to_string(), uri.to_string()))
            })
            .collect())
    }

    /// Saved albums as (name, uri) pairs via pathfinder `libraryV3`.
    pub async fn saved_albums(&self) -> Result<Vec<(String, String)>, SpotifyError> {
        self.cached("saved_albums", |sp| async move { sp.saved_albums_uncached().await })
            .await
    }

    async fn saved_albums_uncached(&self) -> Result<Vec<(String, String)>, SpotifyError> {
        Ok(self
            .library_v3("Albums")
            .await?
            .into_iter()
            .filter_map(|item| {
                let typename = item.get("__typename")?.as_str().unwrap_or("");
                if !typename.contains("Album") {
                    return None;
                }
                let data = item.get("data")?;
                let name = data.get("name")?.as_str()?;
                let uri = item
                    .get("_uri")
                    .or_else(|| data.get("uri"))
                    .and_then(|u| u.as_str())?;
                let artist = data
                    .pointer("/artists/0/name")
                    .or_else(|| data.pointer("/artist/name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                Some((format!("{name} — {artist}"), uri.to_string()))
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mixed_search_results() {
        let json = serde_json::json!({
            "data": { "searchV2": { "topResultsV2": { "itemsV2": [
                { "item": { "data": {
                    "__typename": "Track",
                    "uri": "spotify:track:t1",
                    "name": "Song",
                    "artists": { "items": [
                        { "profile": { "name": "Artist A" }, "uri": "spotify:artist:a1" }
                    ] },
                    "albumOfTrack": {
                        "name": "Album",
                        "uri": "spotify:album:al1",
                        "coverArt": { "sources": [{ "url": "https://i.scdn.co/image/abc" }] }
                    },
                    "duration": { "totalMilliseconds": 180_000 }
                }}},
                { "item": { "data": {
                    "__typename": "Artist",
                    "uri": "spotify:artist:a1",
                    "profile": { "name": "Artist A" }
                }}},
                { "item": { "data": {
                    "__typename": "Playlist",
                    "uri": "spotify:playlist:p1",
                    "name": "My Playlist"
                }}}
            ]}}}
        });
        let res = parse_search_results(&json);
        assert_eq!(res.tracks.len(), 1);
        assert_eq!(res.tracks[0].name, "Song");
        assert_eq!(res.tracks[0].artist(), "Artist A");
        assert_eq!(res.tracks[0].album, "Album");
        assert_eq!(res.tracks[0].duration_ms, 180_000);
        assert_eq!(res.tracks[0].cover_url.as_deref(), Some("https://i.scdn.co/image/abc"));
        assert_eq!(res.artists, vec![("Artist A".into(), "spotify:artist:a1".into())]);
        assert_eq!(res.playlists, vec![("My Playlist".into(), "spotify:playlist:p1".into())]);
    }

    #[cfg(test)]
    impl Spotify {
        pub async fn invalidate_session_for_test(&self) {
            self.inner.session.read().await.shutdown();
        }
    }

    #[test]
    #[ignore = "requires Spotify login"]
    fn reconnects_after_session_closed() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let sp = Spotify::connect(&Config::default()).await.unwrap();
            sp.invalidate_session_for_test().await;
            assert!(sp.inner.session.read().await.is_invalid());
            // Force reconnect (playlists() alone may be served from cache).
            sp.reconnect().await.expect("should reconnect");
            assert!(!sp.inner.session.read().await.is_invalid());
            let playlists = sp.playlists().await.expect("playlists after reconnect");
            assert!(!playlists.is_empty());
            eprintln!("auto-reconnect ok: {} playlists", playlists.len());
        });
    }

    #[test]
    #[ignore = "requires Spotify login; performs and reverts a small library mutation"]
    fn spclient_mutations_work() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let sp = Spotify::connect(&Config::default()).await.unwrap();
            let tracks = sp.search("Daft Punk Around the World").await.unwrap();
            let uri = tracks[0].uri.clone();

            sp.set_liked(&[uri.clone()], true).await.expect("like via pathfinder");
            let (_, flags) = sp.liked_status(&[uri.clone()]).await.expect("liked_status");
            assert_eq!(flags, vec![true], "liked_status should see newly liked track");
            sp.set_liked(&[uri.clone()], false).await.expect("unlike via pathfinder");
            let (_, flags) = sp.liked_status(&[uri.clone()]).await.expect("liked_status");
            assert_eq!(flags, vec![false], "liked_status should see unliked track");

            let (name, pl) = sp
                .create_playlist("rustify-tmp-test", false)
                .await
                .expect("create playlist via spclient");
            let result = async {
                sp.add_to_playlist(&pl, &[uri.clone()]).await?;
                sp.remove_from_playlist(&pl, &[uri.clone()]).await?;
                sp.rename_playlist(&pl, "rustify-tmp-test-2").await?;
                Ok::<_, SpotifyError>(())
            }
            .await;
            let _ = sp.delete_playlist(&pl).await;
            result.expect("playlist edit mutations");
            eprintln!("spclient mutations ok: {name} {pl}");
        });
    }

    #[test]
    #[ignore = "requires Spotify login"]
    fn library_v3_artists_albums_work() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let sp = Spotify::connect(&Config::default()).await.unwrap();
            let artists = sp.followed_artists().await.expect("followed artists via pathfinder");
            let albums = sp.saved_albums().await.expect("saved albums via pathfinder");
            eprintln!("pathfinder library: {} artists, {} albums", artists.len(), albums.len());
            assert!(!artists.is_empty(), "should load followed artists via libraryV3");
        });
    }

    #[test]
    #[ignore = "requires Spotify login"]
    fn probe_home_feed() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let sp = Spotify::connect(&Config::default()).await.unwrap();
            let d = sp.home_feed().await.unwrap();
            eprintln!("greeting: {}, sections: {}, items: {}", d.greeting, d.sections.len(), d.items.len());
            for s in d.sections.iter().take(8) {
                eprintln!("  {}: {} items (first: {})", s.title, s.items.len(), s.items[0].name);
            }
        });
    }

    #[test]
    #[ignore = "requires Spotify login"]
    fn probe_radio_artist_album() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let cfg = Config::default();
            let sp = Spotify::connect(&cfg).await.unwrap();
            let tracks = sp.search("Daft Punk Around the World").await.unwrap();
            assert!(!tracks.is_empty(), "search returned no tracks");
            let t = &tracks[0];
            eprintln!("track: {} {} album_uri={:?} artist_uris={:?}", t.name, t.uri, t.album_uri, t.artist_uris);

            let radio = sp.track_radio(t).await;
            eprintln!("radio: {:?}", radio.as_ref().map(|v| v.len()));
            assert!(radio.unwrap().len() > 10);

            if let Some(uri) = t.artist_uris.first() {
                let view = sp.artist_view(uri).await.unwrap();
                eprintln!("artist view: {} top_tracks={} albums={}", view.name, view.top_tracks.len(), view.albums.len());
                assert!(!view.albums.is_empty());
            }
            if let Some(uri) = &t.album_uri {
                let view = sp.album_view(uri).await.unwrap();
                eprintln!("album view: {} {} tracks={}", view.name, view.year, view.tracks.len());
                assert!(!view.tracks.is_empty());
            }
            eprintln!("liked status: {:?}", sp.liked_status(&[t.uri.clone()]).await);
        });
    }
}

/// Convert a playlist item's raw `item_id` bytes to Spotify's base62 UID.
fn bytes_to_base62(mut bytes: Vec<u8>) -> String {
    while bytes.first() == Some(&0) {
        bytes.remove(0);
    }
    if bytes.is_empty() {
        return "0".into();
    }
    const ALPHABET: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let mut out = Vec::new();
    while !bytes.is_empty() {
        let mut rem = 0u32;
        let mut next = Vec::new();
        for &b in &bytes {
            let cur = (rem << 8) | b as u32;
            let q = cur / 62;
            rem = cur % 62;
            if !next.is_empty() || q != 0 {
                next.push(q as u8);
            }
        }
        out.push(ALPHABET[rem as usize]);
        bytes = next;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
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
