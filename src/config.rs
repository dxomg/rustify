use std::{fs, path::PathBuf, str::FromStr};

use crossterm::event::KeyCode;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::theme::Theme;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("cannot determine a config directory for this platform")]
    NoProjectDirs,
    #[error("config I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("config JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Librespot's default keymaster client ID; works with Spotify's OAuth PKCE flow
/// when paired with a loopback redirect URI.
pub const DEFAULT_CLIENT_ID: &str = "65b708073fc0480ea92a077233ca87bd";
pub const DEFAULT_OAUTH_PORT: u16 = 8989;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, clap::ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// Full track from dzmedia/custom Deezer endpoint, then YTM, then Deezer preview.
    #[default]
    #[value(name = "auto")]
    Auto,
    /// Full track from dzmedia/custom Deezer endpoint (or a 30s official preview).
    Deezer,
    /// Full audio stream from YouTube Music via yt-dlp.
    Ytm,
    /// Official Deezer 30-second preview only.
    Preview,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Auto => "auto",
            Self::Deezer => "deezer",
            Self::Ytm => "ytm",
            Self::Preview => "preview",
        };
        f.write_str(s)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioQuality {
    Low,
    Medium,
    #[default]
    High,
    Best,
}

impl AudioQuality {
    pub fn next(self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Best,
            Self::Best => Self::Low,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Low => Self::Best,
            Self::Medium => Self::Low,
            Self::High => Self::Medium,
            Self::Best => Self::High,
        }
    }

    /// yt-dlp format selector for audio-only streams. Opus-in-WebM is
    /// supported through our WebM/Opus decoder and is often the highest
    /// bitrate option on YouTube Music, while m4a/AAC is preferred at lower
    /// quality tiers for broader compatibility.
    #[allow(dead_code)]
    pub fn ytdlp_format(self) -> &'static str {
        match self {
            // `worstaudio[acodec!=none]` picks YouTube's HE-AAC (mp4a.40.5)
            // stream, which Symphonia cannot decode. Prefer low-bitrate
            // WebM/Opus (handled by our pure-Rust Opus decoder), then AAC-LC.
            Self::Low => "worstaudio[ext=webm][acodec=opus]/worstaudio[acodec=mp4a.40.2]/bestaudio[ext=m4a]/bestaudio",
            Self::Medium => "bestaudio[abr<=130]/bestaudio[ext=m4a]/bestaudio",
            Self::High => "bestaudio[ext=m4a]/bestaudio[ext=webm]/bestaudio",
            Self::Best => "bestaudio/bestaudio[ext=m4a]",
        }
    }

    /// Quality hint passed to a custom Deezer endpoint via `{quality}`.
    pub fn deezer_hint(self) -> &'static str {
        match self {
            Self::Low => "128",
            Self::Medium => "320",
            Self::High => "320",
            Self::Best => "flac",
        }
    }

    /// Preferred format list for the dzmedia `/get_url` proxy.
    pub fn dzmedia_formats(self) -> &'static [&'static str] {
        match self {
            Self::Low => &["MP3_64"],
            Self::Medium => &["MP3_128"],
            Self::High => &["MP3_320", "MP3_256"],
            Self::Best => &["FLAC", "MP3_320", "MP3_256"],
        }
    }
}

impl std::fmt::Display for AudioQuality {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Best => "best",
        };
        f.write_str(s)
    }
}

impl FromStr for AudioQuality {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "low" => Ok(Self::Low),
            "medium" | "med" => Ok(Self::Medium),
            "high" => Ok(Self::High),
            "best" | "lossless" | "flac" => Ok(Self::Best),
            _ => Err(format!("unknown audio quality {s:?}")),
        }
    }
}

impl FromStr for Source {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "deezer" => Ok(Self::Deezer),
            "ytm" => Ok(Self::Ytm),
            "preview" => Ok(Self::Preview),
            _ => Err(format!("unknown source {s:?}")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LyricsFont {
    /// Smallest single-row text (called `mini` in terminal-lyrics).
    #[serde(alias = "mini")]
    Normal,
    /// Larger spaced-out text.
    Compact,
    /// Giant half-block pixel letters (like terminal-lyrics).
    #[default]
    Block,
}

impl LyricsFont {
    /// Same cycle as terminal-lyrics: block → compact → mini.
    pub fn next(self) -> Self {
        match self {
            Self::Block => Self::Compact,
            Self::Compact => Self::Normal,
            Self::Normal => Self::Block,
        }
    }
}

impl std::fmt::Display for LyricsFont {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Normal => "mini",
            Self::Compact => "compact",
            Self::Block => "block",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum LineStyle {
    #[default]
    Highlight,
    Reveal,
    Brighten,
    Plain,
}

impl LineStyle {
    pub fn next(self) -> Self {
        match self {
            Self::Highlight => Self::Reveal,
            Self::Reveal => Self::Brighten,
            Self::Brighten => Self::Plain,
            Self::Plain => Self::Highlight,
        }
    }
}

impl std::fmt::Display for LineStyle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Highlight => "highlight",
            Self::Reveal => "reveal",
            Self::Brighten => "brighten",
            Self::Plain => "plain",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LyricsCase {
    #[serde(alias = "original")]
    AsWritten,
    #[default]
    Lower,
    Upper,
}

impl LyricsCase {
    pub fn next(self) -> Self {
        match self {
            Self::AsWritten => Self::Lower,
            Self::Lower => Self::Upper,
            Self::Upper => Self::AsWritten,
        }
    }

    pub fn apply(self, s: &str) -> String {
        match self {
            Self::AsWritten => s.to_string(),
            Self::Lower => s.to_lowercase(),
            Self::Upper => s.to_uppercase(),
        }
    }
}

impl std::fmt::Display for LyricsCase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::AsWritten => "as_written",
            Self::Lower => "lower",
            Self::Upper => "upper",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LyricsSettings {
    pub enabled: bool,
    pub font: LyricsFont,
    pub line_style: LineStyle,
    pub case: LyricsCase,
    /// Show the full line with sung words highlighted instead of one word at a time.
    pub whole_lines: bool,
    pub show_source: bool,
    pub show_title: bool,
    /// Cava-style spectrum bars under the lyrics.
    pub visualizer: bool,
    /// Lines of context to show above/below the active line.
    pub context_lines: u16,
    /// Global sync offset in milliseconds (negative = earlier).
    pub offset_ms: i64,
    /// Provider priority; known names: "deezer", "lrclib".
    pub providers: Vec<String>,
}

impl Default for LyricsSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            font: LyricsFont::Block,
            line_style: LineStyle::Highlight,
            case: LyricsCase::Lower,
            whole_lines: false,
            show_source: true,
            show_title: true,
            visualizer: true,
            context_lines: 2,
            offset_ms: 0,
            providers: vec!["deezer".into(), "lrclib".into()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct CacheSettings {
    /// Maximum megabytes of downloaded songs to keep (0 disables song caching).
    pub max_songs_mb: u64,
    /// Hours before cached Spotify metadata is refreshed (0 disables metadata caching).
    pub meta_ttl_hours: u64,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            max_songs_mb: 512,
            meta_ttl_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RichPresenceSettings {
    pub enabled: bool,
    /// Discord application/client ID (create an app in the Discord Developer Portal).
    pub discord_client_id: Option<String>,
}

impl Default for RichPresenceSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            discord_client_id: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// Left pane width percentage (20..80).
    pub layout_split: u16,
    pub mouse: bool,
    pub show_status_bar: bool,
    pub show_help_hint: bool,
    /// Show Spotify's "For You" / Daily Mixes / recommendations view.
    pub show_recommendations: bool,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            layout_split: 68,
            mouse: true,
            show_status_bar: true,
            show_help_hint: true,
            show_recommendations: true,
        }
    }
}

/// Customizable key bindings. Values use crossterm key names such as `q`,
/// `space`, `enter`, `esc`, `tab`, `up`, `down`, `f1`, `ctrl+c`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct KeyBindings {
    pub quit: String,
    pub search: String,
    pub play_pause: String,
    pub stop: String,
    pub next: String,
    pub volume_up: String,
    pub volume_down: String,
    pub cycle_source: String,
    pub cycle_quality: String,
    pub toggle_lyrics: String,
    pub toggle_help: String,
    pub settings: String,
    pub queue_add: String,
    pub tab: String,
    pub up: String,
    pub down: String,
    pub enter: String,
    pub view_home: String,
    pub view_search: String,
    pub view_playlists: String,
    pub view_queue: String,
    pub view_discover: String,
    pub view_artists: String,
    pub view_albums: String,
    pub song_radio: String,
    pub open_artist: String,
    pub open_album: String,
    pub toggle_like: String,
    pub create_playlist: String,
    pub rename_playlist: String,
    pub delete_playlist: String,
    pub add_to_playlist: String,
    pub remove_from_playlist: String,
    pub context_menu: String,
    pub refresh_meta: String,
    pub lyrics_offset_earlier: String,
    pub lyrics_offset_later: String,
    pub lyrics_offset_reset: String,
    pub check_updates: String,
}

impl Default for KeyBindings {
    fn default() -> Self {
        Self {
            quit: "q".into(),
            search: "/".into(),
            play_pause: "space".into(),
            stop: "s".into(),
            next: "n".into(),
            volume_up: "+".into(),
            volume_down: "-".into(),
            cycle_source: "r".into(),
            cycle_quality: "Q".into(),
            toggle_lyrics: "l".into(),
            toggle_help: "?".into(),
            settings: "S".into(),
            queue_add: "a".into(),
            tab: "tab".into(),
            up: "up".into(),
            down: "down".into(),
            enter: "enter".into(),
            view_home: "h".into(),
            view_search: "1".into(),
            view_playlists: "2".into(),
            view_queue: "3".into(),
            view_discover: "6".into(),
            view_artists: "4".into(),
            view_albums: "5".into(),
            song_radio: "R".into(),
            open_artist: "A".into(),
            open_album: "E".into(),
            toggle_like: "L".into(),
            create_playlist: "C".into(),
            rename_playlist: "M".into(),
            delete_playlist: "D".into(),
            add_to_playlist: "I".into(),
            remove_from_playlist: "X".into(),
            context_menu: "m".into(),
            refresh_meta: "F".into(),
            lyrics_offset_earlier: ",".into(),
            lyrics_offset_later: ".".into(),
            lyrics_offset_reset: "0".into(),
            check_updates: "U".into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Quit,
    Search,
    PlayPause,
    Stop,
    Next,
    VolumeUp,
    VolumeDown,
    CycleSource,
    CycleQuality,
    ToggleLyrics,
    ToggleHelp,
    Settings,
    QueueAdd,
    Tab,
    Up,
    Down,
    Enter,
    ViewHome,
    ViewSearch,
    ViewPlaylists,
    ViewQueue,
    ViewDiscover,
    ViewArtists,
    ViewAlbums,
    SongRadio,
    OpenArtist,
    OpenAlbum,
    ToggleLike,
    CreatePlaylist,
    RenamePlaylist,
    DeletePlaylist,
    AddToPlaylist,
    RemoveFromPlaylist,
    ContextMenu,
    RefreshMeta,
    LyricsEarlier,
    LyricsLater,
    LyricsReset,
    CheckUpdates,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Action::Quit,
        Action::Search,
        Action::PlayPause,
        Action::Stop,
        Action::Next,
        Action::VolumeUp,
        Action::VolumeDown,
        Action::CycleSource,
        Action::CycleQuality,
        Action::ToggleLyrics,
        Action::ToggleHelp,
        Action::Settings,
        Action::QueueAdd,
        Action::Tab,
        Action::Up,
        Action::Down,
        Action::Enter,
        Action::ViewHome,
        Action::ViewSearch,
        Action::ViewPlaylists,
        Action::ViewQueue,
        Action::ViewDiscover,
        Action::ViewArtists,
        Action::ViewAlbums,
        Action::SongRadio,
        Action::OpenArtist,
        Action::OpenAlbum,
        Action::ToggleLike,
        Action::CreatePlaylist,
        Action::RenamePlaylist,
        Action::DeletePlaylist,
        Action::AddToPlaylist,
        Action::RemoveFromPlaylist,
        Action::ContextMenu,
        Action::RefreshMeta,
        Action::LyricsEarlier,
        Action::LyricsLater,
        Action::LyricsReset,
        Action::CheckUpdates,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Quit => "quit",
            Self::Search => "focus search",
            Self::PlayPause => "pause / resume",
            Self::Stop => "stop",
            Self::Next => "next track",
            Self::VolumeUp => "volume up",
            Self::VolumeDown => "volume down",
            Self::CycleSource => "cycle source",
            Self::CycleQuality => "cycle quality",
            Self::ToggleLyrics => "toggle lyrics",
            Self::ToggleHelp => "toggle help",
            Self::Settings => "settings menu",
            Self::QueueAdd => "add to queue",
            Self::Tab => "switch pane",
            Self::Up => "move up",
            Self::Down => "move down",
            Self::Enter => "play / open",
            Self::ViewHome => "home / library",
            Self::ViewSearch => "search results",
            Self::ViewPlaylists => "playlists",
            Self::ViewQueue => "queue",
            Self::ViewDiscover => "For You / Made For You / top mixes",
            Self::ViewArtists => "followed artists",
            Self::ViewAlbums => "saved albums",
            Self::SongRadio => "song radio for selected track",
            Self::OpenArtist => "artist of selected track",
            Self::OpenAlbum => "album of selected track",
            Self::ToggleLike => "like / unlike selected track",
            Self::CreatePlaylist => "create playlist",
            Self::RenamePlaylist => "rename selected playlist",
            Self::DeletePlaylist => "delete selected playlist",
            Self::AddToPlaylist => "add selected track to playlist",
            Self::RemoveFromPlaylist => "remove track from playlist / Liked Songs",
            Self::ContextMenu => "context menu for selected item",
            Self::RefreshMeta => "refresh cached metadata / current view",
            Self::LyricsEarlier => "lyrics -100ms",
            Self::LyricsLater => "lyrics +100ms",
            Self::LyricsReset => "lyrics offset reset",
            Self::CheckUpdates => "check / install update",
        }
    }

}

impl KeyBindings {
    pub fn get(&self, action: Action) -> &str {
        match action {
            Action::Quit => &self.quit,
            Action::Search => &self.search,
            Action::PlayPause => &self.play_pause,
            Action::Stop => &self.stop,
            Action::Next => &self.next,
            Action::VolumeUp => &self.volume_up,
            Action::VolumeDown => &self.volume_down,
            Action::CycleSource => &self.cycle_source,
            Action::CycleQuality => &self.cycle_quality,
            Action::ToggleLyrics => &self.toggle_lyrics,
            Action::ToggleHelp => &self.toggle_help,
            Action::Settings => &self.settings,
            Action::QueueAdd => &self.queue_add,
            Action::Tab => &self.tab,
            Action::Up => &self.up,
            Action::Down => &self.down,
            Action::Enter => &self.enter,
            Action::ViewHome => &self.view_home,
            Action::ViewSearch => &self.view_search,
            Action::ViewPlaylists => &self.view_playlists,
            Action::ViewQueue => &self.view_queue,
            Action::ViewDiscover => &self.view_discover,
            Action::ViewArtists => &self.view_artists,
            Action::ViewAlbums => &self.view_albums,
            Action::SongRadio => &self.song_radio,
            Action::OpenArtist => &self.open_artist,
            Action::OpenAlbum => &self.open_album,
            Action::ToggleLike => &self.toggle_like,
            Action::CreatePlaylist => &self.create_playlist,
            Action::RenamePlaylist => &self.rename_playlist,
            Action::DeletePlaylist => &self.delete_playlist,
            Action::AddToPlaylist => &self.add_to_playlist,
            Action::RemoveFromPlaylist => &self.remove_from_playlist,
            Action::ContextMenu => &self.context_menu,
            Action::RefreshMeta => &self.refresh_meta,
            Action::LyricsEarlier => &self.lyrics_offset_earlier,
            Action::LyricsLater => &self.lyrics_offset_later,
            Action::LyricsReset => &self.lyrics_offset_reset,
            Action::CheckUpdates => &self.check_updates,
        }
    }

    pub fn set(&mut self, action: Action, value: String) {
        match action {
            Action::Quit => self.quit = value,
            Action::Search => self.search = value,
            Action::PlayPause => self.play_pause = value,
            Action::Stop => self.stop = value,
            Action::Next => self.next = value,
            Action::VolumeUp => self.volume_up = value,
            Action::VolumeDown => self.volume_down = value,
            Action::CycleSource => self.cycle_source = value,
            Action::CycleQuality => self.cycle_quality = value,
            Action::ToggleLyrics => self.toggle_lyrics = value,
            Action::ToggleHelp => self.toggle_help = value,
            Action::Settings => self.settings = value,
            Action::QueueAdd => self.queue_add = value,
            Action::Tab => self.tab = value,
            Action::Up => self.up = value,
            Action::Down => self.down = value,
            Action::Enter => self.enter = value,
            Action::ViewHome => self.view_home = value,
            Action::ViewSearch => self.view_search = value,
            Action::ViewPlaylists => self.view_playlists = value,
            Action::ViewQueue => self.view_queue = value,
            Action::ViewDiscover => self.view_discover = value,
            Action::ViewArtists => self.view_artists = value,
            Action::ViewAlbums => self.view_albums = value,
            Action::SongRadio => self.song_radio = value,
            Action::OpenArtist => self.open_artist = value,
            Action::OpenAlbum => self.open_album = value,
            Action::ToggleLike => self.toggle_like = value,
            Action::CreatePlaylist => self.create_playlist = value,
            Action::RenamePlaylist => self.rename_playlist = value,
            Action::DeletePlaylist => self.delete_playlist = value,
            Action::AddToPlaylist => self.add_to_playlist = value,
            Action::RemoveFromPlaylist => self.remove_from_playlist = value,
            Action::ContextMenu => self.context_menu = value,
            Action::RefreshMeta => self.refresh_meta = value,
            Action::LyricsEarlier => self.lyrics_offset_earlier = value,
            Action::LyricsLater => self.lyrics_offset_later = value,
            Action::LyricsReset => self.lyrics_offset_reset = value,
            Action::CheckUpdates => self.check_updates = value,
        }
    }

    pub fn action_for(&self, key: KeyCode) -> Option<Action> {
        Action::ALL
            .iter()
            .copied()
            .find(|a| parse_key(self.get(*a)) == Some(key))
    }
}

/// Parse a human key name into a crossterm `KeyCode`.
pub fn parse_key(s: &str) -> Option<KeyCode> {
    if s == " " {
        return Some(KeyCode::Char(' '));
    }
    let s = s.trim();
    let lower = s.to_ascii_lowercase();
    match lower.as_str() {
        "esc" | "escape" => Some(KeyCode::Esc),
        "enter" | "return" => Some(KeyCode::Enter),
        "space" | "spacebar" | " " => Some(KeyCode::Char(' ')),
        "tab" => Some(KeyCode::Tab),
        "backtab" => Some(KeyCode::BackTab),
        "backspace" => Some(KeyCode::Backspace),
        "delete" | "del" => Some(KeyCode::Delete),
        "insert" => Some(KeyCode::Insert),
        "home" => Some(KeyCode::Home),
        "end" => Some(KeyCode::End),
        "pageup" | "pgup" => Some(KeyCode::PageUp),
        "pagedown" | "pgdn" => Some(KeyCode::PageDown),
        "up" => Some(KeyCode::Up),
        "down" => Some(KeyCode::Down),
        "left" => Some(KeyCode::Left),
        "right" => Some(KeyCode::Right),
        "f1" => Some(KeyCode::F(1)),
        "f2" => Some(KeyCode::F(2)),
        "f3" => Some(KeyCode::F(3)),
        "f4" => Some(KeyCode::F(4)),
        "f5" => Some(KeyCode::F(5)),
        "f6" => Some(KeyCode::F(6)),
        "f7" => Some(KeyCode::F(7)),
        "f8" => Some(KeyCode::F(8)),
        "f9" => Some(KeyCode::F(9)),
        "f10" => Some(KeyCode::F(10)),
        "f11" => Some(KeyCode::F(11)),
        "f12" => Some(KeyCode::F(12)),
        _ => {
            let mut chars = s.chars();
            let first = chars.next()?;
            if chars.next().is_none() {
                Some(KeyCode::Char(first))
            } else {
                None
            }
        }
    }
}

/// App version including the short git commit it was built from.
pub fn version_with_commit() -> String {
    match option_env!("RUSTIFY_GIT_SHA") {
        Some(sha) if !sha.is_empty() && sha != "unknown" => {
            format!("{} ({sha})", env!("CARGO_PKG_VERSION"))
        }
        _ => env!("CARGO_PKG_VERSION").to_string(),
    }
}

pub fn key_name(code: KeyCode) -> String {
    match code {
        KeyCode::Esc => "Esc".into(),
        KeyCode::Enter => "Enter".into(),
        KeyCode::Char(' ') => "Space".into(),
        KeyCode::Char(c) => c.to_string(),
        KeyCode::Tab => "Tab".into(),
        KeyCode::BackTab => "BackTab".into(),
        KeyCode::Backspace => "Backspace".into(),
        KeyCode::Delete => "Del".into(),
        KeyCode::Insert => "Ins".into(),
        KeyCode::Home => "Home".into(),
        KeyCode::End => "End".into(),
        KeyCode::PageUp => "PgUp".into(),
        KeyCode::PageDown => "PgDn".into(),
        KeyCode::Up => "Up".into(),
        KeyCode::Down => "Down".into(),
        KeyCode::Left => "Left".into(),
        KeyCode::Right => "Right".into(),
        KeyCode::F(n) => format!("F{n}"),
        other => format!("{other:?}"),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// Override the Spotify OAuth client ID.
    pub spotify_client_id: Option<String>,
    /// Port for the local OAuth callback server.
    pub oauth_port: u16,
    /// Override the yt-dlp executable (name on PATH or absolute path).
    pub ytdlp_binary: Option<String>,
    /// yt-dlp search prefix, e.g. "ytsearch1" or "ytmusicsearch1".
    pub ytm_search_prefix: String,
    /// Preferred audio quality: low, medium, high, best.
    pub audio_quality: AudioQuality,
    /// Default audio source on startup.
    pub source: Source,
    /// Automatically advance to the next track when playback finishes.
    pub auto_advance: bool,
    /// Optional dzmedia proxy returning full-length Deezer streams.
    pub dzmedia_url: Option<String>,
    /// Additional public Deezer proxy base URLs to try (auto-detects API shape).
    pub deezer_instances: Option<Vec<String>>,
    /// Override the yt-dlp `-f` format selector entirely.
    pub ytdlp_format: Option<String>,
    /// Optional URL template returning a full-length Deezer stream for a track ID.
    pub deezer_full_url_template: Option<String>,
    /// Optional token/path appended to the Deezer endpoint template via {token}.
    pub deezer_token: Option<String>,
    /// Playback volume from 0.0 to 1.0.
    pub volume: f32,
    /// MB of audio to prefetch ahead of the playhead (0 disables; default 16).
    pub stream_headroom_mb: u64,
    /// Color theme and custom colors.
    pub theme: Theme,
    /// Custom keybindings.
    pub keys: KeyBindings,
    /// Lyrics appearance, timing, and providers.
    pub lyrics: LyricsSettings,
    /// Layout and UI behavior.
    pub ui: UiSettings,
    /// Metadata and song caching.
    pub cache: CacheSettings,
    /// Discord Rich Presence settings.
    pub rich_presence: RichPresenceSettings,
    /// Update channel: `off`, `release` (GitHub Releases), or `nightly` (Actions).
    pub update_channel: UpdateChannel,
    /// Check for updates in the background on startup.
    pub auto_check_updates: bool,
}

/// Which update feed to use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    Off,
    Release,
    #[default]
    Nightly,
}

impl UpdateChannel {
    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Release,
            Self::Release => Self::Nightly,
            Self::Nightly => Self::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Release => "release",
            Self::Nightly => "nightly",
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            spotify_client_id: None,
            oauth_port: DEFAULT_OAUTH_PORT,
            ytdlp_binary: None,
            ytm_search_prefix: "ytsearch1".to_string(),
            audio_quality: AudioQuality::default(),
            source: Source::Auto,
            auto_advance: true,
            ytdlp_format: None,
            dzmedia_url: Some("https://lufts-dzmedia.fly.dev".into()),
            deezer_instances: None,
            deezer_full_url_template: None,
            deezer_token: None,
            volume: 0.85,
            stream_headroom_mb: 16,
            theme: Theme::default(),
            keys: KeyBindings::default(),
            lyrics: LyricsSettings::default(),
            ui: UiSettings::default(),
            cache: CacheSettings::default(),
            rich_presence: RichPresenceSettings::default(),
            update_channel: UpdateChannel::default(),
            auto_check_updates: true,
        }
    }
}

impl Config {
    pub fn dir() -> Result<PathBuf, ConfigError> {
        let dirs = ProjectDirs::from("", "", "rustify").ok_or(ConfigError::NoProjectDirs)?;
        Ok(dirs.config_dir().to_path_buf())
    }

    pub fn path() -> Result<PathBuf, ConfigError> {
        Ok(Self::dir()?.join("config.json"))
    }

    pub fn load() -> Result<Self, ConfigError> {
        let path = Self::path()?;
        if !path.exists() {
            return Ok(Self::default());
        }
        Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
    }

    pub fn save(&self) -> Result<(), ConfigError> {
        let dir = Self::dir()?;
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("config.json"), serde_json::to_string_pretty(self)?)?;
        Ok(())
    }

    pub fn client_id(&self) -> &str {
        self.spotify_client_id.as_deref().unwrap_or(DEFAULT_CLIENT_ID)
    }

    pub fn redirect_uri(&self) -> String {
        format!("http://127.0.0.1:{}/login", self.oauth_port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_sources_case_insensitively() {
        assert_eq!("AUTO".parse::<Source>().unwrap(), Source::Auto);
        assert_eq!("ytm".parse::<Source>().unwrap(), Source::Ytm);
        assert!("bogus".parse::<Source>().is_err());
    }

    #[test]
    fn audio_quality_cycles_and_parses() {
        assert_eq!("FLAC".parse::<AudioQuality>().unwrap(), AudioQuality::Best);
        assert_eq!(AudioQuality::High.next(), AudioQuality::Best);
        assert_eq!(AudioQuality::High.prev(), AudioQuality::Medium);
        assert_eq!(AudioQuality::Best.next(), AudioQuality::Low);
        assert!("bogus".parse::<AudioQuality>().is_err());
        assert!(AudioQuality::Best.ytdlp_format().starts_with("bestaudio"));
        for q in [AudioQuality::Low, AudioQuality::Medium, AudioQuality::High, AudioQuality::Best] {
            assert!(q.ytdlp_format().contains("bestaudio") || q.ytdlp_format().contains("worstaudio"));
        }
        assert!(AudioQuality::Best.ytdlp_format().starts_with("bestaudio/"));
    }

    #[test]
    fn all_default_keybindings_are_unique() {
        let keys = KeyBindings::default();
        let mut seen = std::collections::HashSet::new();
        for action in Action::ALL {
            let code = parse_key(keys.get(*action)).unwrap_or_else(|| panic!("bad key for {action:?}"));
            assert!(seen.insert(code), "duplicate default key for {action:?}");
        }
    }

    #[test]
    fn key_names_roundtrip() {
        for name in ["q", "Q", " ", "?", "/", "enter", "tab", "up"] {
            let code = parse_key(name).unwrap();
            assert!(
                KeyBindings::default().action_for(code).is_some(),
                "no action bound to {name}"
            );
        }
        assert_eq!(parse_key("esc"), Some(KeyCode::Esc));
        assert_eq!(parse_key("f1"), Some(KeyCode::F(1)));
        assert_eq!(parse_key("bogus"), None);
    }

    #[test]
    fn default_config_json_loads_with_new_fields() {
        let json = r#"{"audio_quality":"low","volume":0.7}"#;
        let cfg: Config = serde_json::from_str(json).unwrap();
        assert_eq!(cfg.audio_quality, AudioQuality::Low);
        assert_eq!(cfg.theme.name, "default");
        assert_eq!(cfg.keys.settings, "S");
        assert_eq!(cfg.keys.song_radio, "R");
        assert_eq!(cfg.keys.toggle_like, "L");
        assert_eq!(cfg.keys.view_artists, "4");
        assert_eq!(cfg.keys.context_menu, "m");
        assert_eq!(cfg.keys.refresh_meta, "F");
        assert_eq!(cfg.cache.max_songs_mb, 512);
        assert_eq!(cfg.cache.meta_ttl_hours, 24);
        assert_eq!(cfg.lyrics.providers, vec!["deezer", "lrclib"]);
        assert_eq!(cfg.ui.layout_split, 68);
    }
}
