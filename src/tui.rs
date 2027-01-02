use std::{
    collections::HashSet,
    io,
    time::Duration,
};

use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event as CEvent, KeyCode, KeyEventKind,
        KeyModifiers, MediaKeyCode, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};
use tokio::sync::mpsc;

use crate::{
    block_font, cache,
    icons,
    config::{
        key_name, Action, Config, LineStyle, LyricsFont, Source,
    },
    lyrics::{fetch as fetch_lyrics, Lyrics},
    mpris::{MediaCommand, MediaControl, MediaState},
    player::AudioPlayer,
    rich_presence::{PresenceState, RichPresence},
    settings_ui::{self, SettingsState, TextField},
    sources::{self, AudioSource},
    spotify::{AlbumView, ArtistView, Discovery, SearchResults, Spotify, SpotifyError, TrackInfo},
    theme::ThemeColors,
    updater::{self, UpdateInfo},
};

type TuiResult = Result<(), Box<dyn std::error::Error>>;

/// One row of the unified search list (songs, artists, playlists + headings).
#[derive(Debug, Clone)]
enum SearchEntry {
    Section(String),
    Track(TrackInfo),
    Artist(String, String),
    Playlist(String, String),
}

enum Msg {
    Key(CEvent),
    Tick,
    Tracks(Vec<TrackInfo>),
    SearchResults(SearchResults),
    Playlists(Vec<(String, String)>),
    PlaylistsRefreshed(Vec<(String, String)>),
    PlaylistTracks(String, Option<String>, Vec<TrackInfo>),
    Artists(Vec<(String, String)>),
    Albums(Vec<(String, String)>),
    ArtistDetail(ArtistView),
    AlbumDetail(AlbumView),
    Discovery(Discovery),
    Radio(String, Vec<TrackInfo>),
    LikedStatus(Vec<String>, Vec<bool>),
    Op(String),
    OpError(String),
    Media(MediaCommand),
    Audio(AudioSource, TrackInfo, Option<String>, u64, Option<crate::player::PendingStream>),
    AudioReady(u64),
    Lyrics(Option<Lyrics>, u64),
    ResolveError(String, u64),
    UpdateCheck(Result<Option<UpdateInfo>, String>),
    UpdateInstalled(Result<String, String>),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Home,
    Discover,
    Search,
    Playlists,
    PlaylistTracks,
    Artists,
    Albums,
    Artist,
    Album,
    Radio,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TextPrompt {
    CreatePlaylist,
    RenamePlaylist,
}

#[derive(Clone)]
enum ConfirmAction {
    DeletePlaylist { name: String, uri: String },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAction {
    PlayTrack,
    AddToQueue,
    Like,
    Unlike,
    AddToPlaylist,
    RemoveTrack,
    SongRadio,
    Artist,
    Album,
    OpenCollection,
    CreatePlaylist,
    RenamePlaylist,
    DeletePlaylist,
    ToggleLyrics,
}

impl MenuAction {
    fn label(self) -> &'static str {
        match self {
            Self::PlayTrack => "Play now",
            Self::AddToQueue => "Add to queue",
            Self::Like => "Like track",
            Self::Unlike => "Remove from Liked Songs",
            Self::AddToPlaylist => "Add track to playlist…",
            Self::RemoveTrack => "Remove track from this playlist",
            Self::SongRadio => "Start song radio",
            Self::Artist => "Go to artist",
            Self::Album => "Go to album",
            Self::OpenCollection => "Open",
            Self::CreatePlaylist => "Create new playlist…",
            Self::RenamePlaylist => "Rename playlist…",
            Self::DeletePlaylist => "Delete playlist",
            Self::ToggleLyrics => "Toggle synced lyrics",
        }
    }
}

/// Item a context menu was opened on, so actions apply to that exact item
/// (not merely whatever happens to be selected).
#[derive(Clone)]
enum MenuTarget {
    Track {
        track: TrackInfo,
        idx: usize,
        from_queue: bool,
        in_current_playlist: bool,
    },
    Playlist {
        name: String,
        uri: String,
    },
    Collection {
        name: String,
        uri: String,
        is_artist: bool,
    },
    DiscoveryItem {
        name: String,
        uri: String,
    },
    NowPlaying {
        track: TrackInfo,
    },
}

impl MenuTarget {
    fn title(&self) -> String {
        match self {
            Self::Track { track, .. } | Self::NowPlaying { track } => track.name.clone(),
            Self::Playlist { name, .. }
            | Self::Collection { name, .. }
            | Self::DiscoveryItem { name, .. } => name.clone(),
        }
    }
}

#[derive(Clone)]
enum Overlay {
    Text { kind: TextPrompt, value: String },
    Picker { selected: usize },
    Confirm { action: ConfirmAction },
    Menu { selected: usize, items: Vec<MenuAction>, target: MenuTarget },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    List,
    Queue,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum ChipTarget {
    #[default]
    Home,
    Discover,
    Search,
    Playlists,
    Queue,
}

/// Screen regions recorded during rendering, used to map mouse coordinates.
#[derive(Clone, Copy, Default)]
struct LayoutRects {
    /// Full terminal area (used for centered overlays).
    screen: Rect,
    /// Left library/nav rail outer area.
    nav: Rect,
    /// Scrollable playlist list inside the nav rail.
    nav_list: Rect,
    /// Center content area (below the search bar).
    main: Rect,
    /// Exact scrollable list area (excluding column headers).
    main_rows: Rect,
    /// Exact quick-access card grid area (excluding the Home heading).
    home_grid: Rect,
    /// Clickable navigation shortcuts in the left rail.
    nav_menu: [Rect; 8],
    nav_views: [Option<View>; 8],
    nav_len: usize,
    /// Clickable "+ New playlist" line in the left rail.
    btn_new_playlist: Rect,
    /// Clickable filter/view chips above the center content.
    chips: [Rect; 5],
    chip_targets: [ChipTarget; 5],
    chip_len: usize,
    /// Clickable "For You" section tabs.
    discover_tabs: [Rect; 12],
    discover_tab_len: usize,
    /// Bottom player bar.
    player_bar: Rect,
    /// Right "Now Playing / Lyrics preview" sidebar.
    right: Rect,
    /// Lyrics preview region inside the right sidebar.
    lyrics_preview: Rect,
    search: Rect,
    gauge: Rect,
    volume_slider: Rect,
    btn_prev: Rect,
    btn_play: Rect,
    btn_next: Rect,
    btn_lyrics: Rect,
    btn_queue: Rect,
    btn_settings: Rect,
    btn_help: Rect,
}

impl LayoutRects {
    fn contains(&self, r: Rect, col: u16, row: u16) -> bool {
        col >= r.x && col < r.x.saturating_add(r.width) && row >= r.y && row < r.y.saturating_add(r.height)
    }
}

/// Index of a card in a 2D quick-access grid, or `None` outside the grid.
fn grid_index_at(
    area: Rect,
    col: u16,
    row: u16,
    len: usize,
    columns: usize,
    card_height: u16,
) -> Option<usize> {
    if len == 0 || columns == 0 || card_height == 0 || !in_row(area, row) {
        return None;
    }
    if col < area.x || col >= area.x.saturating_add(area.width) {
        return None;
    }
    let rel_row = row.saturating_sub(area.y) as usize;
    let rel_col = (col.saturating_sub(area.x)) as usize;
    let card_w = (area.width / columns as u16).max(1);
    let card_col = (rel_col / card_w as usize).min(columns - 1);
    let card_row = rel_row / card_height as usize;
    let idx = card_row * columns + card_col;
    (idx < len).then_some(idx)
}

fn in_row(area: Rect, row: u16) -> bool {
    row >= area.y && row < area.y.saturating_add(area.height)
}

fn list_index_at(area: Rect, offset: usize, row: u16, len: usize) -> Option<usize> {
    if len == 0 || !in_row(area, row) {
        return None;
    }
    Some(
        (row.saturating_sub(area.y) as usize)
            .saturating_add(offset)
            .min(len - 1),
    )
}

fn seek_ratio(gauge: Rect, col: u16) -> f64 {
    let x = gauge.x;
    if col < x || col >= x.saturating_add(gauge.width) {
        return 0.0;
    }
    // Last cell maps to 1.0 (100%), not (width-1)/width — important for the
    // 10-cell volume bar where that would cap clicks at 90%.
    let span = gauge.width.saturating_sub(1).max(1) as f64;
    ((col.saturating_sub(x)) as f64 / span).clamp(0.0, 1.0)
}

struct App {
    cfg: Config,
    colors: ThemeColors,
    spotify: Spotify,
    http: reqwest::Client,
    player: AudioPlayer,
    media: MediaControl,
    rich_presence: RichPresence,
    view: View,
    playlist_name: String,
    current_playlist_uri: Option<String>,
    detail_title: String,
    detail_uri: Option<String>,
    pane: Pane,
    input: String,
    editing: bool,
    tracks: Vec<TrackInfo>,
    search_entries: Vec<SearchEntry>,
    playlists: Vec<(String, String)>,
    artists: Vec<(String, String)>,
    albums: Vec<(String, String)>,
    artist_view: Option<ArtistView>,
    album_view: Option<AlbumView>,
    discovery: Discovery,
    discover_section: usize,
    discover_selected: usize,
    artist_tab: bool, // false = Top Tracks, true = Albums
    artist_albums_state: ListState,
    liked: HashSet<String>,
    list_state: ListState,
    nav_state: ListState,
    queue_state: ListState,
    queue: Vec<TrackInfo>,
    queue_index: Option<usize>,
    play_request_id: u64,
    /// Auto-re-resolve a failed playback with a fresh proxy URL.
    retry_req_id: u64,
    retry_count: u8,
    last_fingerprint: Option<String>,
    now_playing: Option<TrackInfo>,
    audio_label: String,
    status: String,
    status_error: bool,
    loading: bool,
    resolving: bool,
    should_quit: bool,
    show_help: bool,
    show_lyrics: bool,
    show_settings: bool,
    settings: SettingsState,
    overlay: Option<Overlay>,
    picker_track: Option<TrackInfo>,
    lyrics: Option<Lyrics>,
    /// (unix seconds, Instant, player position) anchoring Discord timestamps.
    /// Stable during continuous playback; cleared on seek/pause/track change.
    presence_anchor: Option<(i64, std::time::Instant, Duration)>,
    /// Last position written to `last_played.json` (throttles tick saves).
    last_saved_pos_ms: u64,
    /// Queue URIs last written to `last_played.json` (forces save on queue edits).
    last_saved_queue: Vec<String>,
    update_available: Option<UpdateInfo>,
    rects: LayoutRects,
}

struct Restore;

impl Drop for Restore {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
    }
}

pub async fn run(cfg: Config, spotify: Spotify, http: reqwest::Client) -> TuiResult {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    if cfg.ui.mouse {
        execute!(stdout, EnableMouseCapture)?;
    }
    let _restore = Restore;
    let mut terminal = Terminal::new(CrosstermBackend::new(stdout))?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Msg>();
    let key_tx = tx.clone();
    std::thread::spawn(move || {
        while let Ok(ev) = event::read() {
            if key_tx.send(Msg::Key(ev)).is_err() {
                break;
            }
        }
    });
    let tick_tx = tx.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;
            if tick_tx.send(Msg::Tick).is_err() {
                break;
            }
        }
    });

    let (media_tx, mut media_rx) = mpsc::unbounded_channel::<MediaCommand>();
    let media_msg_tx = tx.clone();
    tokio::spawn(async move {
        while let Some(cmd) = media_rx.recv().await {
            if media_msg_tx.send(Msg::Media(cmd)).is_err() {
                break;
            }
        }
    });
    let media = MediaControl::start(media_tx).await;
    let mut list_state = ListState::default();
    list_state.select(Some(0));
    let colors = cfg.theme.resolved();
    let volume = cfg.volume;
    let mut app = App {
        player: AudioPlayer::new(volume),
        media,
        rich_presence: RichPresence::new(&cfg),
        cfg,
        colors,
        spotify,
        http,
        view: View::Home,
        playlist_name: String::new(),
        current_playlist_uri: None,
        detail_title: String::new(),
        detail_uri: None,
        pane: Pane::List,
        input: String::new(),
        editing: false,
        tracks: Vec::new(),
        search_entries: Vec::new(),
        playlists: Vec::new(),
        artists: Vec::new(),
        albums: Vec::new(),
        artist_view: None,
        album_view: None,
        discovery: Discovery::default(),
        discover_section: 0,
        discover_selected: 0,
        artist_tab: false,
        artist_albums_state: ListState::default(),
        liked: HashSet::new(),
        list_state,
        nav_state: ListState::default(),
        queue_state: ListState::default(),
        queue: Vec::new(),
        queue_index: None,
        play_request_id: 0,
        retry_req_id: 0,
        retry_count: 0,
        last_fingerprint: None,
        now_playing: None,
        audio_label: String::new(),
        status: "Loading your playlists…".to_string(),
        status_error: false,
        loading: false,
        resolving: false,
        should_quit: false,
        show_help: false,
        show_lyrics: false,
        show_settings: false,
        settings: SettingsState::default(),
        overlay: None,
        picker_track: None,
        lyrics: None,
        presence_anchor: None,
        last_saved_pos_ms: 0,
        last_saved_queue: Vec::new(),
        update_available: None,
        rects: LayoutRects::default(),
    };
    log::info!(
        "startup v{}: source={} quality={} headroom={}MB cache_limit={}MB",
        crate::config::version_with_commit(),
        app.cfg.source,
        app.cfg.audio_quality,
        app.cfg.stream_headroom_mb,
        app.cfg.cache.max_songs_mb
    );
    app.load_playlists(tx.clone());
    let warm_http = app.http.clone();
    tokio::spawn(async move {
        let yt = crate::yt_proxy::warm_up(&warm_http).await;
        let dz = crate::deezer_proxy::warm_up(&warm_http).await;
        log::info!("discovered {yt} YouTube and {dz} Deezer public proxy instances");
        // Pre-warm keep-alive TLS connections for proxies that worked in a
        // previous session, so the first track after launch connects faster.
        for host in crate::yt_proxy::known_good_hosts().into_iter().take(2) {
            crate::http_stream::preconnect(&host);
        }
    });
    if app.cfg.auto_check_updates && app.cfg.update_channel != crate::config::UpdateChannel::Off {
        let boot_tx = tx.clone();
        let channel = app.cfg.update_channel;
        tokio::spawn(async move {
            if let Ok(Some(info)) = updater::check(channel).await {
                let _ = boot_tx.send(Msg::UpdateCheck(Ok(Some(info))));
            }
        });
    }

    if let Some(last) = crate::last_played::load() {
        let pos = Duration::from_millis(
            last.position_ms.min(last.track.duration_ms.max(0) as u64),
        );
        let mut queue = last.queue;
        if queue.is_empty() {
            queue.push(last.track.clone());
        }
        let idx = last
            .queue_index
            .filter(|i| *i < queue.len())
            .unwrap_or_else(|| {
                queue
                    .iter()
                    .position(|t| t.uri == last.track.uri)
                    .unwrap_or(0)
            });
        if queue[idx].uri != last.track.uri {
            queue[idx] = last.track.clone();
        }
        app.queue = queue;
        app.queue_index = Some(idx);
        app.now_playing = Some(last.track.clone());
        app.last_saved_queue = app.queue.iter().map(|t| t.uri.clone()).collect();
        app.player.set_resume_position(pos);
        app.play_current(tx.clone());
        app.status = format!(
            "Resuming {} at {:02}:{:02}…",
            last.track.name,
            pos.as_secs() / 60,
            pos.as_secs() % 60
        );
        log::info!(
            "resuming last played '{}' at {}ms",
            last.track.name,
            pos.as_millis()
        );
    }

    while let Some(msg) = rx.recv().await {
        app.handle(msg, &tx);
        if app.should_quit {
            break;
        }
        terminal.draw(|f| draw(f, &mut app))?;
    }
    app.save_playback_state(true);
    app.player.stop();
    app.rich_presence.clear();
    Ok(())
}

impl App {
    fn spawn<F, Fut>(&mut self, tx: mpsc::UnboundedSender<Msg>, f: F)
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<Msg, String>> + Send + 'static,
    {
        self.loading = true;
        tokio::spawn(async move {
            match f().await {
                Ok(msg) => {
                    let _ = tx.send(msg);
                }
                Err(err) => {
                    let _ = tx.send(Msg::Error(err));
                }
            }
        });
    }

    fn reload_theme(&mut self) {
        self.colors = self.cfg.theme.resolved();
    }

    fn save_cfg(&mut self) {
        if let Err(err) = self.cfg.save() {
            self.status = format!("Could not save config: {err}");
        }
    }

    fn toggle_mouse_capture(&mut self, enabled: bool) {
        let mut stdout = io::stdout();
        let r = if enabled {
            execute!(stdout, EnableMouseCapture)
        } else {
            execute!(stdout, DisableMouseCapture)
        };
        if let Err(err) = r {
            log::warn!("mouse capture toggle failed: {err}");
        }
    }

    fn load_playlists(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let spotify = self.spotify.clone();
        self.spawn(tx, move || async move {
            spotify
                .playlists()
                .await
                .map(Msg::Playlists)
                .map_err(|e| format!("playlists: {e}"))
        });
    }

    fn do_search(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let query = self.input.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.status = format!("Searching Spotify for “{query}”…");
        self.view = View::Search;
        self.editing = false;
        let spotify = self.spotify.clone();
        self.spawn(tx, move || async move {
            spotify
                .search_all(&query)
                .await
                .map(Msg::SearchResults)
                .map_err(|e| format!("search: {e}"))
        });
    }

    fn open_playlist_index(&mut self, tx: mpsc::UnboundedSender<Msg>, idx: usize) {
        let Some((name, uri)) = self.playlists.get(idx).cloned() else {
            return;
        };
        self.view = View::PlaylistTracks;
        self.playlist_name = name.clone();
        self.current_playlist_uri = Some(uri.clone());
        self.status = format!("Loading playlist “{name}”…");
        let spotify = self.spotify.clone();
        let uri_for_msg = uri.clone();
        self.spawn(tx, move || async move {
            spotify
                .playlist_tracks(&uri)
                .await
                .map(|tracks| Msg::PlaylistTracks(name, Some(uri_for_msg), tracks))
                .map_err(|e| format!("playlist: {e}"))
        });
    }

    fn open_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let idx = self.selected();
        self.open_playlist_index(tx, idx);
    }

    /// Run a Spotify write operation on a background task.
    fn spawn_spotify<F, Fut>(&mut self, tx: mpsc::UnboundedSender<Msg>, f: F)
    where
        F: FnOnce(Spotify) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<String, SpotifyError>> + Send + 'static,
    {
        self.loading = true;
        let spotify = self.spotify.clone();
        tokio::spawn(async move {
            match f(spotify).await {
                Ok(msg) => {
                    let _ = tx.send(Msg::Op(msg));
                }
                Err(err) => {
                    let _ = tx.send(Msg::OpError(err.to_string()));
                }
            }
        });
    }

    fn load_artists(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let spotify = self.spotify.clone();
        self.status = "Loading followed artists…".into();
        self.spawn(tx, move || async move {
            spotify
                .followed_artists()
                .await
                .map(Msg::Artists)
                .map_err(|e| format!("artists: {e}"))
        });
    }

    fn load_albums(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let spotify = self.spotify.clone();
        self.status = "Loading saved albums…".into();
        self.spawn(tx, move || async move {
            spotify
                .saved_albums()
                .await
                .map(Msg::Albums)
                .map_err(|e| format!("albums: {e}"))
        });
    }

    fn load_discovery(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let spotify = self.spotify.clone();
        self.view = View::Discover;
        self.pane = Pane::List;
        self.status = "Loading For You…".into();
        self.spawn(tx, move || async move {
            spotify
                .home_feed()
                .await
                .map(Msg::Discovery)
                .map_err(|e| format!("For You: {e}"))
        });
    }

    /// Open any Spotify collection URI (playlist, album, or artist).
    fn open_uri(&mut self, tx: mpsc::UnboundedSender<Msg>, uri: String) {
        if uri.starts_with("spotify:playlist:") {
            if let Some(pos) = self.playlists.iter().position(|(_, u)| *u == uri) {
                self.open_playlist_index(tx, pos);
                return;
            }
            let name = self
                .discovery
                .items
                .iter()
                .find(|it| it.uri == uri)
                .map(|it| it.name.clone())
                .unwrap_or_else(|| "Playlist".into());
            self.view = View::PlaylistTracks;
            self.playlist_name = name.clone();
            self.current_playlist_uri = Some(uri.clone());
            self.status = format!("Loading playlist “{name}”…");
            let spotify = self.spotify.clone();
            let uri_for_msg = uri.clone();
            self.spawn(tx, move || async move {
                spotify
                    .playlist_tracks(&uri)
                    .await
                    .map(|tracks| Msg::PlaylistTracks(name, Some(uri_for_msg), tracks))
                    .map_err(|e| format!("playlist: {e}"))
            });
        } else if uri.starts_with("spotify:artist:") {
            self.open_artist(tx, uri);
        } else if uri.starts_with("spotify:album:") {
            self.open_album(tx, uri);
        }
    }

    fn discover_item(&self) -> Option<&crate::spotify::DiscoveryItem> {
        self.discovery
            .sections
            .get(self.discover_section)
            .and_then(|s| s.items.get(self.discover_selected))
    }

    fn open_discover_selected(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        if let Some(item) = self.discover_item().cloned() {
            self.open_uri(tx, item.uri);
        }
    }

    fn switch_discover_section(&mut self, delta: isize) {
        let len = self.discovery.sections.len();
        if len == 0 {
            return;
        }
        let next = (self.discover_section as isize + delta).rem_euclid(len as isize) as usize;
        self.discover_section = next;
        self.discover_selected = 0;
        self.status = format!("For You — {}", self.discovery.sections[next].title);
    }

    fn open_artist(&mut self, tx: mpsc::UnboundedSender<Msg>, uri: String) {
        let spotify = self.spotify.clone();
        self.detail_uri = Some(uri.clone());
        self.view = View::Artist;
        self.pane = Pane::List;
        self.artist_tab = false;
        self.status = "Loading artist…".into();
        self.spawn(tx, move || async move {
            spotify
                .artist_view(&uri)
                .await
                .map(Msg::ArtistDetail)
                .map_err(|e| format!("artist: {e}"))
        });
    }

    fn open_album(&mut self, tx: mpsc::UnboundedSender<Msg>, uri: String) {
        let spotify = self.spotify.clone();
        self.detail_uri = Some(uri.clone());
        self.view = View::Album;
        self.pane = Pane::List;
        self.status = "Loading album…".into();
        self.spawn(tx, move || async move {
            spotify
                .album_view(&uri)
                .await
                .map(Msg::AlbumDetail)
                .map_err(|e| format!("album: {e}"))
        });
    }

    /// Selected track from whichever view currently shows a track list.
    fn selected_track(&self) -> Option<TrackInfo> {
        if self.pane == Pane::Queue {
            return self.queue.get(self.queue_state.selected().unwrap_or(0)).cloned();
        }
        match self.view {
            View::Search => match self.search_entries.get(self.selected()) {
                Some(SearchEntry::Track(t)) => Some(t.clone()),
                _ => None,
            },
            View::PlaylistTracks | View::Album | View::Radio => {
                self.tracks.get(self.selected()).cloned()
            }
            View::Artist if !self.artist_tab => self.tracks.get(self.selected()).cloned(),
            _ => None,
        }
    }

    /// Check the configured channel, or download/verify/install a found update.
    fn check_or_install_update(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        if let Some(info) = self.update_available.take() {
            self.status = format!("Downloading and verifying {} (SHA256)…", info.label);
            self.loading = true;
            tokio::spawn(async move {
                let res = updater::download_and_install(&info).await;
                let _ = tx.send(Msg::UpdateInstalled(res));
            });
            return;
        }
        let channel = self.cfg.update_channel;
        if channel == crate::config::UpdateChannel::Off {
            self.status = "Updates are off (Settings → Integrations → update channel)".into();
            return;
        }
        self.status = format!("Checking for {channel:?} updates…");
        self.loading = true;
        tokio::spawn(async move {
            let res = updater::check(channel).await;
            let _ = tx.send(Msg::UpdateCheck(res));
        });
    }

    /// Invalidate metadata cache and reload the current view from Spotify.
    fn refresh_metadata(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        cache::meta().invalidate(None);
        self.status = "Refreshing Spotify metadata…".into();
        match self.view {
            View::Discover => self.load_discovery(tx),
            View::Artists => self.load_artists(tx),
            View::Albums => self.load_albums(tx),
            View::Artist => {
                if let Some(uri) = self.detail_uri.clone() {
                    self.open_artist(tx, uri);
                } else {
                    self.load_playlists(tx);
                }
            }
            View::Album => {
                if let Some(uri) = self.detail_uri.clone() {
                    self.open_album(tx, uri);
                } else {
                    self.load_playlists(tx);
                }
            }
            View::Radio => {
                if let Some(track) = self.now_playing.clone() {
                    self.open_radio(tx, track);
                } else {
                    self.load_playlists(tx);
                }
            }
            View::PlaylistTracks => {
                if let Some(uri) = self.current_playlist_uri.clone() {
                    let name = self.playlist_name.clone();
                    let spotify = self.spotify.clone();
                    self.spawn(tx, move || async move {
                        spotify
                            .playlist_tracks(&uri)
                            .await
                            .map(|tracks| Msg::PlaylistTracks(name, Some(uri), tracks))
                            .map_err(|e| format!("playlist: {e}"))
                    });
                } else {
                    self.load_playlists(tx);
                }
            }
            _ => {
                let pl = self.current_playlist_uri.clone();
                let name = self.playlist_name.clone();
                self.load_playlists(tx.clone());
                if let Some(uri) = pl {
                    let spotify = self.spotify.clone();
                    self.spawn(tx, move || async move {
                        spotify
                            .playlist_tracks(&uri)
                            .await
                            .map(|tracks| Msg::PlaylistTracks(name, Some(uri), tracks))
                            .map_err(|e| format!("playlist: {e}"))
                    });
                }
            }
        }
    }

    fn refresh_liked(&self, tx: &mpsc::UnboundedSender<Msg>) {
        let mut uris: Vec<String> = if self.pane == Pane::Queue {
            self.queue.iter().take(50).map(|t| t.uri.clone()).collect()
        } else {
            self.tracks.iter().take(50).map(|t| t.uri.clone()).collect()
        };
        // Always include the current track so the now-playing heart is accurate
        // even when resuming a song that isn't in the visible list.
        if let Some(np) = &self.now_playing {
            if !uris.contains(&np.uri) {
                uris.push(np.uri.clone());
            }
        }
        if uris.is_empty() {
            return;
        }
        let spotify = self.spotify.clone();
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Ok((uris, flags)) = spotify.liked_status(&uris).await {
                let _ = tx.send(Msg::LikedStatus(uris, flags));
            }
        });
    }

    fn open_radio(&mut self, tx: mpsc::UnboundedSender<Msg>, track: TrackInfo) {
        let spotify = self.spotify.clone();
        let title = format!("Radio — {}", track.name);
        self.status = format!("Loading song radio for “{}”…", track.name);
        self.spawn(tx, move || async move {
            spotify
                .track_radio(&track)
                .await
                .map(|tracks| Msg::Radio(title, tracks))
                .map_err(|e| format!("radio: {e}"))
        });
    }

    fn toggle_like(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let Some(track) = self.selected_track() else {
            self.status = "Select a track to like or unlike".into();
            return;
        };
        let liked = !self.liked.contains(&track.uri);
        if liked {
            self.liked.insert(track.uri.clone());
        } else {
            self.liked.remove(&track.uri);
        }
        let uris = vec![track.uri.clone()];
        self.status = if liked {
            format!("Liked “{}”", track.name)
        } else {
            format!("Removed “{}” from Liked Songs", track.name)
        };
        self.spawn_spotify(tx, move |sp| async move {
            sp.set_liked(&uris, liked).await?;
            Ok(format!("{} “{}”", if liked { "Liked" } else { "Unliked" }, track.name))
        });
    }

    fn create_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        self.spawn_spotify(tx, move |sp| async move {
            let (name, _) = sp.create_playlist(&name, false).await?;
            Ok(format!("Created playlist “{name}”"))
        });
    }

    fn rename_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() {
            return;
        }
        let Some((_, uri)) = self.playlists.get(self.selected()).cloned() else {
            return;
        };
        self.spawn_spotify(tx, move |sp| async move {
            sp.rename_playlist(&uri, &name).await?;
            Ok(format!("Renamed playlist to “{name}”"))
        });
    }

    fn delete_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>, name: String, uri: String) {
        self.spawn_spotify(tx, move |sp| async move {
            sp.delete_playlist(&uri).await?;
            Ok(format!("Deleted playlist “{name}”"))
        });
    }

    fn add_track_to_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>, idx: usize) {
        let track = self.picker_track.take().or_else(|| self.selected_track());
        let (Some(track), Some((pname, uri))) = (track, self.playlists.get(idx).cloned()) else {
            return;
        };
        self.spawn_spotify(tx, move |sp| async move {
            sp.add_to_playlist(&uri, &[track.uri.clone()]).await?;
            Ok(format!("Added “{}” to “{pname}”", track.name))
        });
    }

    fn remove_track(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let Some(track) = self.selected_track() else {
            self.status = "Select a track to remove".into();
            return;
        };
        let is_liked_view = self
            .current_playlist_uri
            .as_deref()
            .is_some_and(|u| u.ends_with(":collection"));
        if is_liked_view {
            self.liked.remove(&track.uri);
            let uris = vec![track.uri.clone()];
            let name = track.name.clone();
            self.spawn_spotify(tx, move |sp| async move {
                sp.set_liked(&uris, false).await?;
                Ok(format!("Removed “{name}” from Liked Songs"))
            });
        } else if let Some(uri) = self.current_playlist_uri.clone() {
            let name = track.name.clone();
            self.spawn_spotify(tx, move |sp| async move {
                sp.remove_from_playlist(&uri, &[track.uri.clone()]).await?;
                Ok(format!("Removed “{name}” from playlist"))
            });
        } else {
            self.status = "Open a playlist or Liked Songs to remove tracks".into();
        }
    }

    fn menu_items_for(&self, target: &MenuTarget) -> Vec<MenuAction> {
        match target {
            MenuTarget::Track {
                track,
                in_current_playlist,
                ..
            } => {
                let mut items = vec![MenuAction::PlayTrack, MenuAction::AddToQueue];
                items.push(if self.liked.contains(&track.uri) {
                    MenuAction::Unlike
                } else {
                    MenuAction::Like
                });
                items.push(MenuAction::AddToPlaylist);
                if *in_current_playlist {
                    items.push(MenuAction::RemoveTrack);
                }
                items.push(MenuAction::SongRadio);
                if track.artist_uris.first().is_some() {
                    items.push(MenuAction::Artist);
                }
                if track.album_uri.is_some() {
                    items.push(MenuAction::Album);
                }
                items
            }
            MenuTarget::Playlist { .. } => vec![
                MenuAction::OpenCollection,
                MenuAction::CreatePlaylist,
                MenuAction::RenamePlaylist,
                MenuAction::DeletePlaylist,
            ],
            MenuTarget::Collection { .. } | MenuTarget::DiscoveryItem { .. } => {
                vec![MenuAction::OpenCollection, MenuAction::CreatePlaylist]
            }
            MenuTarget::NowPlaying { track } => {
                let mut items = vec![MenuAction::ToggleLyrics];
                items.push(if self.liked.contains(&track.uri) {
                    MenuAction::Unlike
                } else {
                    MenuAction::Like
                });
                items.push(MenuAction::SongRadio);
                if track.artist_uris.first().is_some() {
                    items.push(MenuAction::Artist);
                }
                if track.album_uri.is_some() {
                    items.push(MenuAction::Album);
                }
                items
            }
        }
    }

    fn open_menu_for(&mut self, target: MenuTarget) {
        let items = self.menu_items_for(&target);
        if !items.is_empty() {
            self.overlay = Some(Overlay::Menu {
                selected: 0,
                items,
                target,
            });
        }
    }

    fn selected_menu_target(&self) -> Option<MenuTarget> {
        if let Some(track) = self.selected_track() {
            Some(MenuTarget::Track {
                track,
                idx: self.selected(),
                from_queue: self.pane == Pane::Queue,
                in_current_playlist: self.current_playlist_uri.is_some(),
            })
        } else if self.view == View::Discover && self.pane == Pane::List {
            self.discover_item().cloned().map(|it| MenuTarget::DiscoveryItem {
                name: it.name,
                uri: it.uri,
            })
        } else if matches!(self.view, View::Home | View::Playlists) && self.pane == Pane::List {
            self.playlists
                .get(self.selected())
                .cloned()
                .map(|(name, uri)| MenuTarget::Playlist { name, uri })
        } else if self.view == View::Artist && self.artist_tab {
            self.artist_view
                .as_ref()
                .and_then(|v| {
                    v.albums
                        .get(self.artist_albums_state.selected().unwrap_or(0))
                        .cloned()
                })
                .map(|(name, uri)| MenuTarget::Collection {
                    name,
                    uri,
                    is_artist: false,
                })
        } else if self.view == View::Artists {
            self.artists
                .get(self.selected())
                .cloned()
                .map(|(name, uri)| MenuTarget::Collection {
                    name,
                    uri,
                    is_artist: true,
                })
        } else if self.view == View::Albums {
            self.albums
                .get(self.selected())
                .cloned()
                .map(|(name, uri)| MenuTarget::Collection {
                    name,
                    uri,
                    is_artist: false,
                })
        } else {
            None
        }
    }

    fn open_menu(&mut self) {
        if let Some(target) = self.selected_menu_target() {
            self.open_menu_for(target);
        }
    }

    fn run_menu_action(
        &mut self,
        tx: mpsc::UnboundedSender<Msg>,
        action: MenuAction,
        target: MenuTarget,
    ) {
        self.overlay = None;
        let target_track = match &target {
            MenuTarget::Track { track, .. } | MenuTarget::NowPlaying { track } => Some(track.clone()),
            _ => None,
        };
        match action {
            MenuAction::PlayTrack => {
                if let MenuTarget::Track {
                    idx, from_queue, ..
                } = &target
                {
                    let idx = *idx;
                    if *from_queue {
                        self.queue_state.select(Some(idx));
                        self.queue_index = Some(idx);
                    } else {
                        self.list_state.select(Some(idx));
                        self.queue = self.tracks.clone();
                        self.queue_index = Some(idx);
                        self.queue_state.select(Some(idx));
                    }
                    self.play_current(tx);
                }
            }
            MenuAction::AddToQueue => {
                if let Some(track) = target_track {
                    self.queue.push(track.clone());
                    self.status = format!("Queued: {}", track.name);
                    if self.queue_index.is_none() {
                        self.queue_index = Some(0);
                        self.play_current(tx);
                    }
                }
            }
            MenuAction::Like | MenuAction::Unlike => {
                if let Some(track) = target_track {
                    let liked = action == MenuAction::Like;
                    if liked {
                        self.liked.insert(track.uri.clone());
                    } else {
                        self.liked.remove(&track.uri);
                    }
                    let uris = vec![track.uri.clone()];
                    self.status = if liked {
                        format!("Liked “{}”", track.name)
                    } else {
                        format!("Removed “{}” from Liked Songs", track.name)
                    };
                    self.spawn_spotify(tx, move |sp| async move {
                        sp.set_liked(&uris, liked).await?;
                        Ok(format!("{} “{}”", if liked { "Liked" } else { "Unliked" }, track.name))
                    });
                }
            }
            MenuAction::AddToPlaylist => {
                if target_track.is_some() {
                    self.picker_track = target_track;
                    self.overlay = Some(Overlay::Picker { selected: 0 });
                }
            }
            MenuAction::RemoveTrack => {
                if let Some(track) = target_track {
                    let is_liked_view = self
                        .current_playlist_uri
                        .as_deref()
                        .is_some_and(|u| u.ends_with(":collection"));
                    if is_liked_view {
                        self.liked.remove(&track.uri);
                        let uris = vec![track.uri.clone()];
                        let name = track.name.clone();
                        self.spawn_spotify(tx, move |sp| async move {
                            sp.set_liked(&uris, false).await?;
                            Ok(format!("Removed “{name}” from Liked Songs"))
                        });
                    } else if let Some(uri) = self.current_playlist_uri.clone() {
                        let name = track.name.clone();
                        self.spawn_spotify(tx, move |sp| async move {
                            sp.remove_from_playlist(&uri, &[track.uri.clone()]).await?;
                            Ok(format!("Removed “{name}” from playlist"))
                        });
                    }
                }
            }
            MenuAction::SongRadio => {
                if let Some(track) = target_track {
                    self.open_radio(tx, track);
                }
            }
            MenuAction::Artist => {
                if let Some(uri) = target_track.and_then(|t| t.artist_uris.into_iter().next()) {
                    self.open_artist(tx, uri);
                }
            }
            MenuAction::Album => {
                if let Some(uri) = target_track.and_then(|t| t.album_uri) {
                    self.open_album(tx, uri);
                }
            }
            MenuAction::OpenCollection => match target {
                MenuTarget::Playlist { name, uri } => {
                    if let Some(idx) = self.playlists.iter().position(|(n, _)| *n == name) {
                        self.list_state.select(Some(idx));
                    }
                    self.current_playlist_uri = Some(uri.clone());
                    self.playlist_name = name.clone();
                    self.view = View::PlaylistTracks;
                    self.pane = Pane::List;
                    let spotify = self.spotify.clone();
                    self.spawn(tx, move || async move {
                        spotify
                            .playlist_tracks(&uri)
                            .await
                            .map(|tracks| Msg::PlaylistTracks(name, Some(uri), tracks))
                            .map_err(|e| format!("playlist: {e}"))
                    });
                }
                MenuTarget::Collection { uri, is_artist, .. } => {
                    if is_artist {
                        self.open_artist(tx, uri);
                    } else {
                        self.open_album(tx, uri);
                    }
                }
                MenuTarget::DiscoveryItem { uri, .. } => self.open_uri(tx, uri),
                _ => {}
            },
            MenuAction::CreatePlaylist => {
                self.overlay = Some(Overlay::Text {
                    kind: TextPrompt::CreatePlaylist,
                    value: String::new(),
                });
            }
            MenuAction::RenamePlaylist => {
                let name = match &target {
                    MenuTarget::Playlist { name, .. } => name.clone(),
                    _ => String::new(),
                };
                self.overlay = Some(Overlay::Text {
                    kind: TextPrompt::RenamePlaylist,
                    value: name,
                });
            }
            MenuAction::DeletePlaylist => {
                if let MenuTarget::Playlist { name, uri } = target {
                    self.overlay = Some(Overlay::Confirm {
                        action: ConfirmAction::DeletePlaylist { name, uri },
                    });
                }
            }
            MenuAction::ToggleLyrics => {
                self.show_lyrics = !self.show_lyrics;
            }
        }
    }

    fn play_current(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let Some(idx) = self.queue_index else {
            return;
        };
        let Some(track) = self.queue.get(idx).cloned() else {
            return;
        };
        self.play_request_id = self.play_request_id.wrapping_add(1);
        let req_id = self.play_request_id;
        log::info!(
            "play_current req={} '{}' source={} quality={}",
            req_id,
            track.display(),
            self.cfg.source,
            self.cfg.audio_quality
        );
        // Preserve the outgoing track's position before switching songs.
        if !self.player.is_done() {
            self.save_playback_state(true);
        }
        self.status = format!("Resolving audio for {}…", track.name);
        self.resolving = true;
        self.now_playing = Some(track.clone());
        self.presence_anchor = None;
        self.refresh_liked(&tx);
        self.audio_label = "resolving…".to_string();
        self.lyrics = None;
        self.player.stop();
        let lyric_http = self.http.clone();
        let lyric_track = track.clone();
        let lyric_cfg = self.cfg.clone();
        let lyric_tx = tx.clone();
        tokio::spawn(async move {
            let lyrics = fetch_lyrics(&lyric_http, &lyric_track, &lyric_cfg.lyrics).await;
            let _ = lyric_tx.send(Msg::Lyrics(lyrics, req_id));
        });
        let cache_key = cache::audio().key(
            &track.uri,
            &self.cfg.audio_quality.to_string(),
            &self.cfg.source.to_string(),
        );
        if let Some(path) = cache::audio().get(&cache_key) {
            self.audio_label = "cached song".to_string();
            let cached = AudioSource {
                url: String::new(),
                headers: Vec::new(),
                via: self.cfg.source,
                label: "cached song".to_string(),
                deezer_id: None,
                cached_path: Some(path),
                fingerprint: None,
            };
            log::info!("cache HIT complete req={} key={}", req_id, cache_key);
            let _ = tx.send(Msg::Audio(cached, track, None, req_id, None));
            return;
        }
        let http = self.http.clone();
        let cfg = self.cfg.clone();
        let (stream_tx, stream_rx) = tokio::sync::oneshot::channel::<AudioSource>();
        let started_from_partial = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Start immediately from a previously cached prefix and splice into the
        // freshly resolved stream when it arrives (no waiting on the proxy).
        if let Some((path, cached_len, fingerprint)) = cache::audio().partial(&cache_key) {
            log::info!(
                "cache HIT partial req={} key={} len={} fp={}",
                req_id,
                cache_key,
                cached_len,
                fingerprint
            );
            started_from_partial.store(true, std::sync::atomic::Ordering::SeqCst);
            self.audio_label = "cached prefix → streaming".to_string();
            let partial = AudioSource {
                url: String::new(),
                headers: Vec::new(),
                via: self.cfg.source,
                label: "cached prefix".to_string(),
                deezer_id: None,
                cached_path: Some(path.clone()),
                fingerprint: Some(fingerprint.clone()),
            };
            let pending = crate::player::PendingStream {
                rx: stream_rx,
                cached_path: path,
                cached_len,
                expected_fingerprint: fingerprint,
            };
            let _ = tx.send(Msg::Audio(partial, track.clone(), None, req_id, Some(pending)));
        }
        let flag = started_from_partial.clone();
        let resolve_started = std::time::Instant::now();
        tokio::spawn(async move {
            match sources::resolve(&http, &track, cfg.source, &cfg).await {
                Ok(audio) => {
                    log::info!(
                        "resolved req={} in {:?}: label='{}' fp={:?} url_host={}",
                        req_id,
                        resolve_started.elapsed(),
                        audio.label,
                        audio.fingerprint,
                        audio.url.split('/').nth(2).unwrap_or("?")
                    );
                    let instant = flag.load(std::sync::atomic::Ordering::SeqCst);
                    let _ = stream_tx.send(audio.clone());
                    if !instant {
                        let _ = tx.send(Msg::Audio(audio, track, Some(cache_key), req_id, None));
                    }
                }
                Err(err) => {
                    log::warn!("resolve failed req={} after {:?}: {err}", req_id, resolve_started.elapsed());
                    drop(stream_tx);
                    if !flag.load(std::sync::atomic::Ordering::SeqCst) {
                        let _ = tx.send(Msg::ResolveError(err.to_string(), req_id));
                    } else {
                        log::warn!("live handoff after cached prefix failed: {err}");
                    }
                }
            }
        });
    }

    fn play_next(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        match self.queue_index {
            Some(i) if i + 1 < self.queue.len() => {
                self.queue_index = Some(i + 1);
                self.queue_state.select(Some(i + 1));
                self.play_current(tx);
            }
            _ => {
                self.play_request_id = self.play_request_id.wrapping_add(1);
                self.player.stop();
                self.resolving = false;
                self.now_playing = None;
                self.queue_index = None;
                self.status = "End of queue".to_string();
            }
        }
    }

    fn play_previous(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        if self.player.position() > Duration::from_secs(3) {
            self.player.seek(Duration::ZERO);
            self.status = "Restarted".into();
            return;
        }
        match self.queue_index {
            Some(i) if i > 0 => {
                self.queue_index = Some(i - 1);
                self.queue_state.select(Some(i - 1));
                self.play_current(tx);
            }
            _ => self.player.seek(Duration::ZERO),
        }
    }

    /// Handle OS media keys / MPRIS commands uniformly.
    fn handle_media_command(&mut self, cmd: MediaCommand, tx: mpsc::UnboundedSender<Msg>) {
        match cmd {
            MediaCommand::Play => {
                if self.player.is_paused() && self.now_playing.is_some() {
                    self.toggle_pause();
                } else if self.now_playing.is_none() {
                    self.activate(tx);
                }
            }
            MediaCommand::Pause => {
                if self.now_playing.is_some() && !self.player.is_paused() {
                    self.toggle_pause();
                }
            }
            MediaCommand::PlayPause => {
                if self.now_playing.is_some() {
                    self.toggle_pause();
                } else {
                    self.activate(tx);
                }
            }
            MediaCommand::Stop => self.stop_playback(),
            MediaCommand::Next => self.play_next(tx),
            MediaCommand::Previous => self.play_previous(tx),
            MediaCommand::Seek(offset_us) => {
                let cur = self.player.position();
                let target = if offset_us >= 0 {
                    cur.saturating_add(Duration::from_micros(offset_us as u64))
                } else {
                    cur.saturating_sub(Duration::from_micros(offset_us.unsigned_abs()))
                };
                self.player.seek(target);
                self.presence_anchor = None;
                self.publish_media();
            }
            MediaCommand::SetPosition(us) => {
                self.player.seek(Duration::from_micros(us.max(0) as u64));
                self.presence_anchor = None;
                self.publish_media();
            }
            MediaCommand::Volume(v) => {
                self.player.set_volume(v as f32);
                self.cfg.volume = v as f32;
                self.save_cfg();
                self.status = format!("Volume {:.0}%", v * 100.0);
            }
            MediaCommand::RaiseVolume | MediaCommand::LowerVolume => {
                let delta = if matches!(cmd, MediaCommand::RaiseVolume) { 0.05 } else { -0.05 };
                self.player.set_volume(self.player.volume() + delta);
                self.cfg.volume = self.player.volume();
                self.save_cfg();
                self.status = format!("Volume {:.0}%", self.player.volume() * 100.0);
            }
        }
    }

    fn publish_media(&mut self) {
        let status = if self.now_playing.is_none() {
            "Stopped"
        } else if self.player.is_paused() {
            "Paused"
        } else {
            "Playing"
        };
        let (title, artist, album, duration_us, cover_url, track_uri) = match &self.now_playing {
            Some(t) => (
                t.name.clone(),
                t.artist(),
                t.album.clone(),
                (t.duration_ms.max(0) as i64) * 1000,
                t.cover_url.clone(),
                Some(t.uri.clone()),
            ),
            None => (String::new(), String::new(), String::new(), 0, None, None),
        };
        self.media.update(MediaState {
            status,
            title: title.clone(),
            artist: artist.clone(),
            album: album.clone(),
            duration_us,
            position_us: self.player.position().as_micros().min(i64::MAX as u128) as i64,
            volume: self.player.volume() as f64,
            cover_url: cover_url.clone(),
        });
        // Anchor Discord timestamps to (wall clock, player position) so they
        // stay stable during playback instead of oscillating at second
        // boundaries, and resync immediately on seek/pause/resume/stall.
        let pos = self.player.position();
        let now_instant = std::time::Instant::now();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let (anchor_wall, _, anchor_pos) = if status == "Playing" {
            let anchor = match self.presence_anchor {
                Some((wall, instant, anchor_pos)) => {
                    let predicted = anchor_pos
                        .saturating_add(now_instant.saturating_duration_since(instant));
                    if pos.abs_diff(predicted) > Duration::from_secs(5) {
                        (now, now_instant, pos)
                    } else {
                        (wall, instant, anchor_pos)
                    }
                }
                None => (now, now_instant, pos),
            };
            self.presence_anchor = Some(anchor);
            anchor
        } else {
            self.presence_anchor = None;
            (now, now_instant, pos)
        };
        let elapsed = anchor_pos.as_secs() as i64;
        let started_at = anchor_wall.saturating_sub(elapsed);
        let total_secs = duration_us / 1_000_000;
        let ends_at = if status == "Playing" && total_secs > elapsed {
            started_at.saturating_add(total_secs)
        } else {
            0
        };
        self.rich_presence.update(PresenceState {
            title: title.clone(),
            artist: artist.clone(),
            album: album.clone(),
            cover_url,
            track_uri,
            playing: status == "Playing",
            started_at,
            ends_at,
        });
    }

    /// Persist the current track and position for resume across restarts.
    /// `force` writes even when the position has barely moved (on track change
    /// or quit); ticks throttle to one write per ~2s of playback.
    fn save_playback_state(&mut self, force: bool) {
        let Some(track) = self.now_playing.clone() else {
            return;
        };
        let pos_ms = self.player.position().as_millis() as u64;
        let queue_uris: Vec<String> = self.queue.iter().map(|t| t.uri.clone()).collect();
        let queue_changed = queue_uris != self.last_saved_queue;
        if !force && !queue_changed && pos_ms.abs_diff(self.last_saved_pos_ms) < 2000 {
            return;
        }
        crate::last_played::save(
            &track,
            Duration::from_millis(pos_ms),
            &self.queue,
            self.queue_index,
        );
        self.last_saved_pos_ms = pos_ms;
        self.last_saved_queue = queue_uris;
    }

    fn stop_playback(&mut self) {
        self.save_playback_state(true);
        self.play_request_id = self.play_request_id.wrapping_add(1);
        self.player.stop();
        self.resolving = false;
        self.now_playing = None;
        self.presence_anchor = None;
        self.status = "Stopped".into();
    }

    fn selected(&self) -> usize {
        match self.pane {
            Pane::List => self.list_state.selected().unwrap_or(0),
            Pane::Queue => self.queue_state.selected().unwrap_or(0),
        }
    }

    fn move_selection(&mut self, delta: isize) {
        let (len, state) = match self.pane {
            Pane::List if self.view == View::Discover => {
                let len = self
                    .discovery
                    .sections
                    .get(self.discover_section)
                    .map(|s| s.items.len())
                    .unwrap_or(0);
                if len == 0 {
                    return;
                }
                let cur = self.discover_selected as isize;
                self.discover_selected = (cur + delta).clamp(0, len as isize - 1) as usize;
                return;
            }
            Pane::List if self.view == View::Artist && self.artist_tab => (
                self.artist_view.as_ref().map(|v| v.albums.len()).unwrap_or(0),
                &mut self.artist_albums_state,
            ),
            Pane::List => (
                match self.view {
                    View::Home | View::Playlists => self.playlists.len(),
                    View::Artists => self.artists.len(),
                    View::Albums => self.albums.len(),
                    View::Search => self.search_entries.len(),
                    _ => self.tracks.len(),
                },
                &mut self.list_state,
            ),
            Pane::Queue => (self.queue.len(), &mut self.queue_state),
        };
        if len == 0 {
            return;
        }
        let cur = state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
        state.select(Some(next));
    }

    /// Play the selected item (or open the selected playlist).
    fn activate(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        match self.pane {
            Pane::Queue => {
                self.queue_index = Some(self.selected());
                self.play_current(tx);
            }
            Pane::List => match self.view {
                View::Discover => self.open_discover_selected(tx),
                View::Home | View::Playlists => self.open_playlist(tx),
                View::Search => match self.search_entries.get(self.selected()).cloned() {
                    Some(SearchEntry::Track(track)) => {
                        self.queue = self.tracks.clone();
                        self.queue_index = self.tracks.iter().position(|t| t.uri == track.uri);
                        self.queue_state.select(self.queue_index);
                        self.play_current(tx);
                    }
                    Some(SearchEntry::Artist(_, uri))
                    | Some(SearchEntry::Playlist(_, uri)) => self.open_uri(tx, uri),
                    _ => {}
                },
                View::Artists => {
                    if let Some((_, uri)) = self.artists.get(self.selected()).cloned() {
                        self.open_artist(tx, uri);
                    }
                }
                View::Albums => {
                    if let Some((_, uri)) = self.albums.get(self.selected()).cloned() {
                        self.open_album(tx, uri);
                    }
                }
                View::Artist if self.artist_tab => {
                    if let Some((_, uri)) = self
                        .artist_view
                        .as_ref()
                        .and_then(|v| v.albums.get(self.artist_albums_state.selected().unwrap_or(0)))
                        .cloned()
                    {
                        self.open_album(tx, uri);
                    }
                }
                _ => {
                    if self.tracks.is_empty() {
                        return;
                    }
                    self.queue = self.tracks.clone();
                    self.queue_index = Some(self.selected());
                    self.queue_state.select(self.queue_index);
                    self.play_current(tx);
                }
            },
        }
    }

    fn toggle_pause(&mut self) {
        if self.now_playing.is_some() {
            self.player.toggle_pause();
            self.status = if self.player.is_paused() {
                "Paused".into()
            } else {
                "Resumed".into()
            };
            self.publish_media();
        }
    }

    /// Resolve the item under the cursor for right-click context menus.
    fn target_at(&self, col: u16, row: u16) -> Option<MenuTarget> {
        let r = &self.rects;
        if r.contains(r.nav_list, col, row) {
            let idx = list_index_at(r.nav_list, self.nav_state.offset(), row, self.playlists.len())?;
            let (name, uri) = self.playlists.get(idx)?.clone();
            return Some(MenuTarget::Playlist { name, uri });
        }
        if r.contains(r.home_grid, col, row) && self.pane != Pane::Queue {
            if self.view == View::Discover {
                let section = self.discovery.sections.get(self.discover_section)?;
                let idx = grid_index_at(
                    r.home_grid,
                    col,
                    row,
                    section.items.len(),
                    App::home_grid_columns(r.home_grid.width),
                    4,
                )?;
                let item = section.items.get(idx)?.clone();
                return Some(MenuTarget::DiscoveryItem { name: item.name, uri: item.uri });
            }
            let idx = grid_index_at(
                r.home_grid,
                col,
                row,
                self.playlists.len(),
                App::home_grid_columns(r.home_grid.width),
                4,
            )?;
            let (name, uri) = self.playlists.get(idx)?.clone();
            return Some(MenuTarget::Playlist { name, uri });
        }
        if r.contains(r.main_rows, col, row) {
            if self.pane == Pane::Queue {
                let idx =
                    list_index_at(r.main_rows, self.queue_state.offset(), row, self.queue.len())?;
                let track = self.queue.get(idx)?.clone();
                return Some(MenuTarget::Track {
                    track,
                    idx,
                    from_queue: true,
                    in_current_playlist: false,
                });
            }
            if self.view == View::Artist && self.artist_tab {
                let items = &self.artist_view.as_ref()?.albums;
                let idx = list_index_at(
                    r.main_rows,
                    self.artist_albums_state.offset(),
                    row,
                    items.len(),
                )?;
                let (name, uri) = items.get(idx)?.clone();
                return Some(MenuTarget::Collection {
                    name,
                    uri,
                    is_artist: false,
                });
            }
            let (items, is_artist): (&[(String, String)], bool) = match self.view {
                View::Artists => (&self.artists, true),
                View::Albums => (&self.albums, false),
                _ => (&[], false),
            };
            if !items.is_empty() {
                let idx = list_index_at(r.main_rows, self.list_state.offset(), row, items.len())?;
                let (name, uri) = items.get(idx)?.clone();
                return Some(MenuTarget::Collection {
                    name,
                    uri,
                    is_artist,
                });
            }
            if self.view == View::Search {
                let idx =
                    list_index_at(r.main_rows, self.list_state.offset(), row, self.search_entries.len())?;
                return match self.search_entries.get(idx)? {
                    SearchEntry::Track(track) => Some(MenuTarget::Track {
                        track: track.clone(),
                        idx,
                        from_queue: false,
                        in_current_playlist: false,
                    }),
                    SearchEntry::Artist(name, uri) => Some(MenuTarget::Collection {
                        name: name.clone(),
                        uri: uri.clone(),
                        is_artist: true,
                    }),
                    SearchEntry::Playlist(name, uri) => Some(MenuTarget::Collection {
                        name: name.clone(),
                        uri: uri.clone(),
                        is_artist: false,
                    }),
                    SearchEntry::Section(_) => None,
                };
            }
            let idx = list_index_at(r.main_rows, self.list_state.offset(), row, self.tracks.len())?;
            let track = self.tracks.get(idx)?.clone();
            return Some(MenuTarget::Track {
                track,
                idx,
                from_queue: false,
                in_current_playlist: self.current_playlist_uri.is_some(),
            });
        }
        if (r.contains(r.right, col, row) || r.contains(r.player_bar, col, row))
            && self.now_playing.is_some()
        {
            return Some(MenuTarget::NowPlaying {
                track: self.now_playing.clone()?,
            });
        }
        None
    }

    fn handle_mouse(&mut self, me: MouseEvent, tx: mpsc::UnboundedSender<Msg>) {
        if self.show_help {
            if me.kind == MouseEventKind::Down(MouseButton::Left) {
                self.show_help = false;
            }
            return;
        }
        if self.show_lyrics {
            if me.kind == MouseEventKind::Down(MouseButton::Left) {
                self.show_lyrics = false;
            }
            return;
        }
        if self.show_settings {
            match me.kind {
                MouseEventKind::ScrollUp => self.settings_move(-1),
                MouseEventKind::ScrollDown => self.settings_move(1),
                MouseEventKind::Down(MouseButton::Left) => {
                    let chunks = settings_ui::layout_chunks(self.rects.screen);
                    if chunks.len() >= 2 {
                        if let Some(tab) = settings_ui::tab_at(chunks[0], me.column) {
                            self.settings.tab = tab;
                            self.settings.selected = 0;
                        } else if let Some(idx) = settings_ui::row_at(
                            chunks[1],
                            self.settings.selected,
                            self.settings.tab.rows(),
                            me.row,
                        ) {
                            self.settings.selected = idx;
                            self.settings_enter(&tx);
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        let (col, row) = (me.column, me.row);
        if me.kind == MouseEventKind::Down(MouseButton::Right) {
            if self.overlay.is_some() {
                self.overlay = None;
            } else if let Some(target) = self.target_at(col, row) {
                self.open_menu_for(target);
            }
            return;
        }
        if self.overlay.is_some() {
            // Overlay rows are rendered inside a centered popup; map clicks there.
            if let MouseEventKind::Down(MouseButton::Left) = me.kind {
                let len = match self.overlay.as_ref() {
                    Some(Overlay::Menu { items, .. }) => items.len(),
                    Some(Overlay::Picker { .. }) => self.playlists.len(),
                    Some(Overlay::Confirm { .. }) => 2,
                    _ => 0,
                };
                let popup = centered_rect(50, 50, self.rects.screen);
                let is_confirm = matches!(self.overlay, Some(Overlay::Confirm { .. }));
                let inner = Rect {
                    x: popup.x.saturating_add(2),
                    y: popup.y.saturating_add(if is_confirm { 3 } else { 2 }),
                    width: popup.width.saturating_sub(4),
                    height: popup.height.saturating_sub(4),
                };
                if let Some(idx) = list_index_at(inner, 0, row, len) {
                    match self.overlay.take() {
                        Some(Overlay::Menu { items, target, .. }) => {
                            if let Some(action) = items.get(idx).copied() {
                                self.run_menu_action(tx, action, target);
                            }
                        }
                        Some(Overlay::Picker { .. }) => self.add_track_to_playlist(tx, idx),
                        Some(Overlay::Confirm { action }) => {
                            let ConfirmAction::DeletePlaylist { name, uri } = action;
                            self.delete_playlist(tx, name, uri);
                        }
                        other => self.overlay = other,
                    }
                }
            }
            return;
        }
        let r = &self.rects;
        let in_nav_list = r.contains(r.nav_list, col, row);
        let in_rows = r.contains(r.main_rows, col, row);
        let in_grid = r.contains(r.home_grid, col, row);
        let in_search = r.contains(r.search, col, row);
        let in_gauge = r.contains(r.gauge, col, row);

        match me.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if me.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
                if in_nav_list {
                    let len = self.playlists.len();
                    if len > 0 {
                        let cur = self.nav_state.selected().unwrap_or(0) as isize;
                        let next = (cur + delta).clamp(0, len as isize - 1) as usize;
                        self.nav_state.select(Some(next));
                    }
                } else if in_rows || in_grid {
                    self.pane = if self.pane == Pane::Queue { Pane::Queue } else { Pane::List };
                    self.move_selection(delta);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if in_search {
                    self.editing = true;
                    return;
                }
                if in_gauge {
                    self.seek_to_column(col);
                    return;
                }
                if r.contains(r.volume_slider, col, row) {
                    self.set_volume_from_column(col);
                    return;
                }
                if r.contains(r.btn_lyrics, col, row) {
                    if self.now_playing.is_some() {
                        self.show_lyrics = true;
                    }
                    return;
                }
                if r.contains(r.btn_queue, col, row) {
                    self.pane = Pane::Queue;
                    return;
                }
                if r.contains(r.btn_settings, col, row) {
                    self.show_settings = true;
                    return;
                }
                if r.contains(r.btn_help, col, row) {
                    self.show_help = true;
                    return;
                }
                if r.contains(r.btn_prev, col, row) {
                    self.player.seek(Duration::ZERO);
                    self.status = "Restarted".into();
                    return;
                }
                if r.contains(r.btn_play, col, row) {
                    self.toggle_pause();
                    return;
                }
                if r.contains(r.btn_next, col, row) {
                    self.play_next(tx);
                    return;
                }
                if r.contains(r.btn_new_playlist, col, row) {
                    self.overlay = Some(Overlay::Text {
                        kind: TextPrompt::CreatePlaylist,
                        value: String::new(),
                    });
                    return;
                }
                // Clickable navigation shortcuts.
                for i in 0..r.nav_len {
                    if r.contains(r.nav_menu[i], col, row) {
                        match r.nav_views[i] {
                            Some(view) => self.switch_to_view(view, tx),
                            None => {
                                self.pane = Pane::Queue;
                                self.status = "Queue".into();
                            }
                        }
                        return;
                    }
                }
                // Clickable "For You" section tabs.
                for i in 0..r.discover_tab_len {
                    if self.view == View::Discover && r.contains(r.discover_tabs[i], col, row) {
                        self.discover_section = i;
                        self.discover_selected = 0;
                        if let Some(s) = self.discovery.sections.get(i) {
                            self.status = format!("For You — {}", s.title);
                        }
                        return;
                    }
                }
                // Clickable filter/view chips.
                for i in 0..r.chip_len {
                    if r.contains(r.chips[i], col, row) {
                        self.activate_chip(r.chip_targets[i], tx);
                        return;
                    }
                }
                if r.contains(r.right, col, row) {
                    if self.now_playing.is_some() {
                        self.show_lyrics = true;
                    }
                    return;
                }
                if in_nav_list {
                    if let Some(idx) = list_index_at(
                        r.nav_list,
                        self.nav_state.offset(),
                        row,
                        self.playlists.len(),
                    ) {
                        self.nav_state.select(Some(idx));
                        self.open_playlist_index(tx, idx);
                    }
                    return;
                }
                if in_grid
                    && matches!(self.view, View::Home | View::Discover)
                    && self.pane != Pane::Queue
                {
                    self.pane = Pane::List;
                    let (len, card_h) = if self.view == View::Discover {
                        (
                            self.discovery
                                .sections
                                .get(self.discover_section)
                                .map(|s| s.items.len())
                                .unwrap_or(0),
                            4,
                        )
                    } else {
                        (self.playlists.len(), 4)
                    };
                    if let Some(idx) = grid_index_at(
                        r.home_grid,
                        col,
                        row,
                        len,
                        App::home_grid_columns(r.home_grid.width),
                        card_h,
                    ) {
                        if self.view == View::Discover {
                            self.discover_selected = idx;
                        } else {
                            self.list_state.select(Some(idx));
                        }
                        self.activate(tx);
                        return;
                    }
                }
                if in_rows {
                    if self.pane == Pane::Queue {
                        if let Some(idx) = list_index_at(
                            r.main_rows,
                            self.queue_state.offset(),
                            row,
                            self.queue.len(),
                        ) {
                            self.queue_state.select(Some(idx));
                            self.activate(tx);
                        }
                    } else if self.view == View::Artist && self.artist_tab {
                        let len = self.artist_view.as_ref().map(|v| v.albums.len()).unwrap_or(0);
                        if let Some(idx) =
                            list_index_at(r.main_rows, self.artist_albums_state.offset(), row, len)
                        {
                            self.artist_albums_state.select(Some(idx));
                            self.activate(tx);
                        }
                    } else if self.view == View::Discover {
                        self.pane = Pane::List;
                        let len = self
                            .discovery
                            .sections
                            .get(self.discover_section)
                            .map(|s| s.items.len())
                            .unwrap_or(0);
                        if let Some(idx) = list_index_at(r.main_rows, 0, row, len) {
                            self.discover_selected = idx;
                            self.activate(tx);
                        }
                    } else {
                        self.pane = Pane::List;
                        let len = match self.view {
                            View::Home | View::Playlists => self.playlists.len(),
                            View::Artists => self.artists.len(),
                            View::Albums => self.albums.len(),
                            _ => self.tracks.len(),
                        };
                        if let Some(idx) =
                            list_index_at(r.main_rows, self.list_state.offset(), row, len)
                        {
                            self.list_state.select(Some(idx));
                            self.activate(tx);
                        }
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if in_gauge => {
                self.seek_to_column(col);
            }
            MouseEventKind::Drag(MouseButton::Left) if r.contains(r.volume_slider, col, row) => {
                self.set_volume_from_column(col);
            }
            _ => {}
        }
    }

    fn switch_to_view(&mut self, view: View, tx: mpsc::UnboundedSender<Msg>) {
        match view {
            View::Home => {
                self.view = View::Home;
                self.pane = Pane::List;
                self.status = "Home".into();
            }
            View::Discover => self.load_discovery(tx),
            View::Search => {
                self.view = View::Search;
                self.pane = Pane::List;
                self.status = "Search results".into();
            }
            View::Playlists => {
                self.view = View::Playlists;
                self.pane = Pane::List;
                self.status = "Playlists".into();
            }
            View::Artists => self.load_artists(tx),
            View::Albums => self.load_albums(tx),
            _ => {}
        }
    }

    fn activate_chip(&mut self, target: ChipTarget, tx: mpsc::UnboundedSender<Msg>) {
        match target {
            ChipTarget::Home => {
                self.view = View::Home;
                self.pane = Pane::List;
                self.status = "Home".into();
            }
            ChipTarget::Discover => self.load_discovery(tx),
            ChipTarget::Search => {
                self.editing = true;
            }
            ChipTarget::Playlists => {
                self.view = View::Playlists;
                self.pane = Pane::List;
                self.status = "Playlists".into();
            }
            ChipTarget::Queue => {
                self.pane = Pane::Queue;
                self.status = "Queue".into();
            }
        }
    }

    fn home_grid_columns(width: u16) -> usize {
        if width >= 64 { 3 } else { 2 }
    }

    fn set_volume_from_column(&mut self, col: u16) {
        let slider = self.rects.volume_slider;
        let ratio = seek_ratio(slider, col) as f32;
        self.player.set_volume(ratio);
        self.cfg.volume = ratio;
        self.status = format!("Volume {:.0}%", ratio * 100.0);
        self.save_cfg();
    }

    fn seek_to_column(&mut self, col: u16) {
        let Some(track) = &self.now_playing else {
            return;
        };
        let ratio = seek_ratio(self.rects.gauge, col);
        let target = Duration::from_millis((ratio * track.duration_ms.max(0) as f64) as u64);
        self.player.seek(target);
        self.status = format!("Seeked to {:02}:{:02}", target.as_secs() / 60, target.as_secs() % 60);
        self.presence_anchor = None;
        self.publish_media();
    }

    fn handle(&mut self, msg: Msg, tx: &mpsc::UnboundedSender<Msg>) {
        if matches!(
            msg,
            Msg::Key(_)
                | Msg::Tracks(_)
                | Msg::SearchResults(_)
                | Msg::Playlists(_)
                | Msg::PlaylistTracks(_, _, _)
                | Msg::Artists(_)
                | Msg::Albums(_)
                | Msg::ArtistDetail(_)
                | Msg::AlbumDetail(_)
                | Msg::Discovery(_)
                | Msg::Radio(_, _)
                | Msg::LikedStatus(_, _)
                | Msg::Op(_)
                | Msg::OpError(_)
                | Msg::Media(_)
                | Msg::Audio(_, _, _, _, _)
                | Msg::AudioReady(_)
                | Msg::Lyrics(_, _)
                | Msg::ResolveError(_, _)
                | Msg::UpdateCheck(_)
                | Msg::UpdateInstalled(_)
        ) {
            self.status_error = false;
        }
        match msg {
            Msg::Key(CEvent::Key(key)) if key.kind != KeyEventKind::Press => {}
            Msg::Key(CEvent::Key(key)) => self.handle_key(key, tx.clone()),
            Msg::Key(CEvent::Mouse(me)) => self.handle_mouse(me, tx.clone()),
            Msg::Key(_) => {}
            Msg::Media(cmd) => self.handle_media_command(cmd, tx.clone()),
            Msg::Tick => {
                self.publish_media();
                self.save_playback_state(false);
                if let Some(err) = self.player.last_error() {
                    log::warn!("playback error: {err}");
                    if self.retry_req_id != self.play_request_id {
                        self.retry_req_id = self.play_request_id;
                        self.retry_count = 0;
                    }
                    // A stalled/expired proxy URL or truncated response is often
                    // transient: re-resolve the current track with a fresh URL
                    // (starting instantly from its cached prefix) before giving up.
                    if self.retry_count < 2 && self.queue_index.is_some() {
                        if let Some(fp) = self.last_fingerprint.clone() {
                            if fp.starts_with("ytm:") {
                                crate::yt_proxy::mark_bad_fingerprint(&fp);
                            }
                        }
                        self.retry_count += 1;
                        log::warn!(
                            "auto re-resolving track (attempt {}/2) after: {err}",
                            self.retry_count
                        );
                        self.status = format!("Reconnecting to audio source ({}/2)…", self.retry_count);
                        self.play_current(tx.clone());
                    } else {
                        self.status = format!("playback error: {err}");
                        self.status_error = true;
                        self.now_playing = None;
                    }
                } else if !self.resolving && self.now_playing.is_some() && self.player.is_done() {
                    // End of track: advance only when auto-advance is on,
                    // otherwise just stop playback.
                    if self.cfg.auto_advance {
                        self.play_next(tx.clone());
                    } else {
                        self.player.stop();
                        self.resolving = false;
                        self.now_playing = None;
                        self.status = "Finished".into();
                    }
                }
            }
            Msg::Tracks(tracks) => {
                self.loading = false;
                self.view = View::Search;
                self.tracks = tracks.clone();
                self.search_entries = tracks.into_iter().map(SearchEntry::Track).collect();
                self.list_state.select(Some(0));
                self.pane = Pane::List;
                self.status = format!("{} Spotify track(s)", self.tracks.len());
                self.refresh_liked(tx);
            }
            Msg::SearchResults(results) => {
                self.loading = false;
                self.view = View::Search;
                self.pane = Pane::List;
                let mut entries = Vec::new();
                if !results.tracks.is_empty() {
                    entries.push(SearchEntry::Section("Songs".into()));
                    entries.extend(results.tracks.iter().cloned().map(SearchEntry::Track));
                }
                if !results.artists.is_empty() {
                    entries.push(SearchEntry::Section("Artists".into()));
                    entries.extend(
                        results
                            .artists
                            .iter()
                            .cloned()
                            .map(|(name, uri)| SearchEntry::Artist(name, uri)),
                    );
                }
                if !results.playlists.is_empty() {
                    entries.push(SearchEntry::Section("Playlists".into()));
                    entries.extend(
                        results
                            .playlists
                            .iter()
                            .cloned()
                            .map(|(name, uri)| SearchEntry::Playlist(name, uri)),
                    );
                }
                self.status = format!(
                    "Search: {} songs, {} artists, {} playlists",
                    results.tracks.len(),
                    results.artists.len(),
                    results.playlists.len()
                );
                self.tracks = results.tracks;
                self.search_entries = entries;
                self.list_state.select(Some(0));
                self.refresh_liked(tx);
            }
            Msg::PlaylistsRefreshed(playlists) => {
                self.playlists = playlists;
                let len = self.playlists.len();
                if len == 0 {
                    self.nav_state.select(None);
                } else {
                    let cur = self.nav_state.selected().unwrap_or(0).min(len - 1);
                    self.nav_state.select(Some(cur));
                }
            }
            Msg::Playlists(playlists) => {
                self.loading = false;
                self.playlists = playlists;
                self.list_state.select(Some(0));
                self.nav_state.select(Some(0));
                self.status = format!("{} playlist(s) — {} to search", self.playlists.len(), self.cfg.keys.search);
            }
            Msg::PlaylistTracks(name, uri, tracks) => {
                self.loading = false;
                self.playlist_name = name.clone();
                self.current_playlist_uri = uri;
                self.view = View::PlaylistTracks;
                self.tracks = tracks;
                self.list_state.select(Some(0));
                self.pane = Pane::List;
                self.status = format!("{} track(s) in “{name}”", self.tracks.len());
                self.refresh_liked(tx);
            }
            Msg::Artists(artists) => {
                self.loading = false;
                self.artists = artists;
                self.view = View::Artists;
                self.pane = Pane::List;
                self.list_state.select(Some(0));
                self.status = format!("{} followed artist(s)", self.artists.len());
            }
            Msg::Albums(albums) => {
                self.loading = false;
                self.albums = albums;
                self.view = View::Albums;
                self.pane = Pane::List;
                self.list_state.select(Some(0));
                self.status = format!("{} saved album(s)", self.albums.len());
            }
            Msg::ArtistDetail(view) => {
                self.loading = false;
                self.detail_title = view.name.clone();
                self.tracks = view.top_tracks.clone();
                self.artist_view = Some(view);
                self.view = View::Artist;
                self.pane = Pane::List;
                self.list_state.select(Some(0));
                self.artist_albums_state.select(Some(0));
                self.status = format!("Artist “{}” — Tab for albums", self.detail_title);
                self.refresh_liked(tx);
            }
            Msg::AlbumDetail(view) => {
                self.loading = false;
                self.detail_title = if view.year.is_empty() {
                    format!("{} — {}", view.name, view.artist)
                } else {
                    format!("{} ({}) — {}", view.name, view.year, view.artist)
                };
                self.tracks = view.tracks.clone();
                self.album_view = Some(view);
                self.view = View::Album;
                self.pane = Pane::List;
                self.list_state.select(Some(0));
                self.status = format!("Album “{}”", self.detail_title);
                self.refresh_liked(tx);
            }
            Msg::Discovery(d) => {
                self.loading = false;
                self.discovery = d;
                self.discover_section = self
                    .discovery
                    .sections
                    .iter()
                    .position(|s| {
                        let t = s.title.to_ascii_lowercase();
                        t.contains("made for") || t.contains("top mixes")
                    })
                    .unwrap_or(0);
                self.discover_selected = 0;
                self.view = View::Discover;
                self.pane = Pane::List;
                self.status = format!(
                    "{} — {} section(s), {} mix(es) & recommendation(s)",
                    self.discovery.greeting,
                    self.discovery.sections.len(),
                    self.discovery.items.len()
                );
            }
            Msg::Radio(title, tracks) => {
                self.loading = false;
                self.detail_title = title.clone();
                self.tracks = tracks;
                self.view = View::Radio;
                self.pane = Pane::List;
                self.list_state.select(Some(0));
                self.status = format!("{} ({} track(s))", title, self.tracks.len());
                self.refresh_liked(tx);
            }
            Msg::LikedStatus(uris, flags) => {
                for (uri, liked) in uris.iter().zip(flags) {
                    if liked {
                        self.liked.insert(uri.clone());
                    } else {
                        self.liked.remove(uri);
                    }
                }
            }
            Msg::Op(msg) => {
                self.loading = false;
                self.status = msg;
                let tx2 = tx.clone();
                let sp = self.spotify.clone();
                tokio::spawn(async move {
                    let _ = sp.playlists().await.map(|p| tx2.send(Msg::PlaylistsRefreshed(p)));
                });
            }
            Msg::Audio(audio, track, cache_key, req_id, pending) => {
                if req_id != self.play_request_id {
                    return;
                }
                self.resolving = false;
                log::info!(
                    "audio handed to player req={} label='{}' pending={} fp={:?}",
                    req_id,
                    audio.label,
                    pending.is_some(),
                    audio.fingerprint
                );
                if let Some(fp) = audio.fingerprint.as_deref() {
                    self.last_fingerprint = Some(fp.to_string());
                }
                self.audio_label = audio.label.clone();
                self.status = format!("Buffering {}…", track.name);
                let ready_tx = tx.clone();
                let on_ready = Box::new(move || {
                    let _ = ready_tx.send(Msg::AudioReady(req_id));
                });
                self.player.play(audio, cache_key, pending, Some(on_ready));
            }
            Msg::AudioReady(req_id) => {
                if req_id != self.play_request_id {
                    return;
                }
                self.resolving = false;
                self.retry_count = 0;
                if let Some(track) = &self.now_playing {
                    log::info!("audio PLAYING req={} '{}' label='{}'", req_id, track.name, self.audio_label);
                    self.status = format!(
                        "Playing {} — {} ({:?})",
                        track.name, self.audio_label, self.cfg.source
                    );
                }
            }
            Msg::Lyrics(lyrics, req_id) => {
                if req_id != self.play_request_id {
                    return;
                }
                self.lyrics = lyrics;
            }
            Msg::ResolveError(err, req_id) => {
                if req_id != self.play_request_id {
                    return;
                }
                self.loading = false;
                self.resolving = false;
                self.now_playing = None;
                log::warn!("resolve error req={req_id}: {err}");
                self.status = err;
                self.status_error = true;
            }
            Msg::UpdateCheck(res) => {
                self.loading = false;
                match res {
                    Ok(Some(info)) => {
                        self.status = format!("Update available: {} — press U to install", info.label);
                        self.update_available = Some(info);
                    }
                    Ok(None) => self.status = "Up to date".into(),
                    Err(err) => {
                        log::warn!("update check failed: {err}");
                        self.status = format!("Update check failed: {err}");
                        self.status_error = true;
                    }
                }
            }
            Msg::UpdateInstalled(res) => {
                self.loading = false;
                match res {
                    Ok(msg) => {
                        log::info!("{msg}");
                        self.status = msg;
                        self.update_available = None;
                        // On Windows the detached helper swaps the binary and
                        // relaunches once this process exits.
                        if cfg!(windows) {
                            self.should_quit = true;
                        }
                    }
                    Err(err) => {
                        log::warn!("update install failed: {err}");
                        self.status = format!("Update failed: {err}");
                        self.status_error = true;
                    }
                }
            }
            Msg::OpError(err) => {
                log::warn!("operation failed: {err}");
                self.loading = false;
                self.status = err;
                self.status_error = true;
            }
            Msg::Error(err) => {
                self.loading = false;
                self.resolving = false;
                self.now_playing = None;
                self.status = err.clone();
                self.status_error = true;
                let lower = err.to_ascii_lowercase();
                if lower.contains("connection")
                    || lower.contains("session")
                    || lower.contains("closed")
                    || lower.contains("broken pipe")
                {
                    log::warn!("Spotify connection error ({err}); attempting reconnect");
                    self.status = "Spotify connection lost — reconnecting…".into();
                    let sp = self.spotify.clone();
                    let tx2 = tx.clone();
                    tokio::spawn(async move {
                        match sp.reconnect().await {
                            Ok(()) => {
                                let _ = tx2.send(Msg::Op("Reconnected to Spotify".into()));
                            }
                            Err(e) => {
                                let _ = tx2.send(Msg::OpError(format!("Spotify reconnect failed: {e}")));
                            }
                        }
                    });
                }
            }
        }
    }

    // ---- settings screen -------------------------------------------------

    fn settings_move(&mut self, delta: i32) {
        let count = self.settings.tab.rows() as i32;
        if count == 0 {
            return;
        }
        let next = (self.settings.selected as i32 + delta).rem_euclid(count);
        self.settings.selected = next as usize;
    }

    fn settings_step(&mut self, dir: i32, tx: &mpsc::UnboundedSender<Msg>) {
        if self.settings.tab == settings_ui::SettingsTab::Keys {
            if let Some(action) = Action::ALL.get(self.settings.selected).copied() {
                self.settings.rebind = Some(action);
            }
            return;
        }
        self.settings_change(dir, tx);
    }

    fn settings_change(&mut self, dir: i32, tx: &mpsc::UnboundedSender<Msg>) {
        let tab = self.settings.tab;
        let idx = self.settings.selected;
        let prev_mouse = self.cfg.ui.mouse;
        let prev_volume = self.cfg.volume;
        let prev_source = self.cfg.source;
        let prev_quality = self.cfg.audio_quality;
        // Text fields are only opened with Enter; cycling them is a no-op.
        let _ = settings_ui::cycle(&mut self.cfg, tab, idx, dir);
        if self.cfg.ui.mouse != prev_mouse {
            self.toggle_mouse_capture(self.cfg.ui.mouse);
        }
        if (self.cfg.volume - prev_volume).abs() > f32::EPSILON {
            self.player.set_volume(self.cfg.volume);
        }
        if !self.cfg.ui.show_recommendations && self.view == View::Discover {
            self.view = View::Home;
        }
        self.reload_theme();
        self.save_cfg();
        if (self.cfg.source != prev_source || self.cfg.audio_quality != prev_quality)
            && self.queue_index.is_some()
        {
            self.status = format!("Source: {} / {} — reloading track…", self.cfg.source, self.cfg.audio_quality);
            self.play_current(tx.clone());
        }
    }

    fn settings_enter(&mut self, tx: &mpsc::UnboundedSender<Msg>) {
        let tab = self.settings.tab;
        let idx = self.settings.selected;
        match tab {
            settings_ui::SettingsTab::Updates if idx == 2 => {
                self.check_or_install_update(tx.clone());
            }
            settings_ui::SettingsTab::Credits => {}
            settings_ui::SettingsTab::Keys => {
                if let Some(action) = Action::ALL.get(idx).copied() {
                    self.settings.rebind = Some(action);
                }
            }
            settings_ui::SettingsTab::Ui if idx == 1 => {
                self.settings_change(1, tx);
            }
            settings_ui::SettingsTab::Theme if idx == 9 => {
                self.cfg.theme.clear_overrides();
                self.reload_theme();
                self.save_cfg();
            }
            settings_ui::SettingsTab::Theme if (1..=8).contains(&idx) => {
                let field = match idx {
                    1 => TextField::Accent,
                    2 => TextField::Highlight,
                    3 => TextField::Info,
                    4 => TextField::Fg,
                    5 => TextField::Muted,
                    6 => TextField::Dim,
                    7 => TextField::Error,
                    _ => TextField::BarBg,
                };
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            settings_ui::SettingsTab::Audio if idx == 7 => {
                let field = TextField::StreamHeadroom;
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            settings_ui::SettingsTab::Audio if idx == 4 || idx == 5 => {
                let field = if idx == 4 { TextField::DzmediaUrl } else { TextField::YtdlpFormat };
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            settings_ui::SettingsTab::Cache if idx == 0 => {
                let field = TextField::CacheLimit;
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            settings_ui::SettingsTab::Integrations if idx == 1 => {
                let field = TextField::DiscordClientId;
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            _ => {
                self.settings_change(1, tx);
            }
        }
    }

    fn handle_settings_key(&mut self, key: crossterm::event::KeyEvent, tx: &mpsc::UnboundedSender<Msg>) {
        self.rich_presence.set_config(&self.cfg);
        if let Some(action) = self.settings.rebind {
            match key.code {
                KeyCode::Esc => self.settings.rebind = None,
                code => {
                    self.cfg.keys.set(action, rebind_name(code));
                    self.settings.rebind = None;
                    self.save_cfg();
                    self.status = format!("{} → {}", action.label(), self.cfg.keys.get(action));
                }
            }
            return;
        }
        if let Some((_, value)) = self.settings.text_edit.as_mut() {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => value.push(c),
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Enter => {
                    let (field, value) = self.settings.text_edit.take().unwrap();
                    field.set(&mut self.cfg, value);
                    self.reload_theme();
                    self.save_cfg();
                }
                KeyCode::Esc => self.settings.text_edit = None,
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Esc => {
                self.show_settings = false;
                self.save_cfg();
            }
            KeyCode::Tab => {
                self.settings.tab = self.settings.tab.next();
                self.settings.selected = 0;
            }
            KeyCode::BackTab => {
                self.settings.tab = self.settings.tab.prev();
                self.settings.selected = 0;
            }
            KeyCode::Right | KeyCode::Char('l') | KeyCode::Char('+') | KeyCode::Char('=') => {
                self.settings_step(1, tx)
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('-') => self.settings_step(-1, tx),
            KeyCode::Down | KeyCode::Char('j') => self.settings_move(1),
            KeyCode::Up | KeyCode::Char('k') => self.settings_move(-1),
            KeyCode::Enter => self.settings_enter(tx),
            _ => {}
        }
    }

    fn handle_overlay_key(&mut self, key: crossterm::event::KeyEvent, tx: mpsc::UnboundedSender<Msg>) {
        let Some(overlay) = self.overlay.take() else { return };
        match overlay {
            Overlay::Text { kind, mut value } => match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    value.push(c);
                    self.overlay = Some(Overlay::Text { kind, value });
                }
                KeyCode::Backspace => {
                    value.pop();
                    self.overlay = Some(Overlay::Text { kind, value });
                }
                KeyCode::Enter => match kind {
                    TextPrompt::CreatePlaylist => self.create_playlist(tx, value),
                    TextPrompt::RenamePlaylist => self.rename_playlist(tx, value),
                },
                KeyCode::Esc => self.status = "Cancelled".into(),
                _ => self.overlay = Some(Overlay::Text { kind, value }),
            },
            Overlay::Picker { selected } => match key.code {
                KeyCode::Esc => self.status = "Cancelled".into(),
                KeyCode::Down | KeyCode::Char('j') => {
                    let next = (selected + 1).min(self.playlists.len().saturating_sub(1));
                    self.overlay = Some(Overlay::Picker { selected: next });
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.overlay = Some(Overlay::Picker { selected: selected.saturating_sub(1) });
                }
                KeyCode::Enter => self.add_track_to_playlist(tx, selected),
                _ => self.overlay = Some(Overlay::Picker { selected }),
            },
            Overlay::Confirm { action } => match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    let ConfirmAction::DeletePlaylist { name, uri } = action;
                    self.delete_playlist(tx, name, uri);
                }
                KeyCode::Esc | KeyCode::Char('n') | KeyCode::Char('N') => {
                    self.status = "Cancelled".into();
                }
                _ => self.overlay = Some(Overlay::Confirm { action }),
            },
            Overlay::Menu { selected, items, target } => match key.code {
                KeyCode::Esc => self.status = "Cancelled".into(),
                KeyCode::Down | KeyCode::Char('j') => {
                    let next = (selected + 1).min(items.len().saturating_sub(1));
                    self.overlay = Some(Overlay::Menu { selected: next, items, target });
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.overlay = Some(Overlay::Menu {
                        selected: selected.saturating_sub(1),
                        items,
                        target,
                    });
                }
                KeyCode::Enter => {
                    let action = items.get(selected).copied();
                    if let Some(action) = action {
                        self.run_menu_action(tx, action, target);
                    }
                }
                _ => self.overlay = Some(Overlay::Menu { selected, items, target }),
            },
        }
    }

    fn handle_key(&mut self, key: crossterm::event::KeyEvent, tx: mpsc::UnboundedSender<Msg>) {
        if let KeyCode::Media(mk) = key.code {
            let cmd = match mk {
                MediaKeyCode::Play => Some(MediaCommand::Play),
                MediaKeyCode::Pause => Some(MediaCommand::Pause),
                MediaKeyCode::PlayPause => Some(MediaCommand::PlayPause),
                MediaKeyCode::Stop => Some(MediaCommand::Stop),
                MediaKeyCode::TrackNext | MediaKeyCode::FastForward => Some(MediaCommand::Next),
                MediaKeyCode::TrackPrevious | MediaKeyCode::Rewind | MediaKeyCode::Reverse => {
                    Some(MediaCommand::Previous)
                }
                MediaKeyCode::RaiseVolume => Some(MediaCommand::RaiseVolume),
                MediaKeyCode::LowerVolume => Some(MediaCommand::LowerVolume),
                _ => None,
            };
            if let Some(cmd) = cmd {
                self.handle_media_command(cmd, tx);
            }
            return;
        }
        if self.overlay.is_some() {
            self.handle_overlay_key(key, tx);
            return;
        }
        if self.editing {
            match key.code {
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.input.push(c);
                }
                KeyCode::Backspace => {
                    self.input.pop();
                }
                KeyCode::Enter => self.do_search(tx),
                KeyCode::Esc => self.editing = false,
                _ => {}
            }
            return;
        }

        if self.show_settings {
            self.handle_settings_key(key, &tx);
            return;
        }

        let action = self.cfg.keys.action_for(key.code);

        if self.show_help {
            if matches!(action, Some(Action::ToggleHelp) | Some(Action::Enter))
                || key.code == KeyCode::Esc
            {
                self.show_help = false;
            }
            return;
        }

        if self.show_lyrics {
            match action {
                Some(Action::Quit) => self.should_quit = true,
                Some(Action::ToggleLyrics) => self.show_lyrics = false,
                Some(Action::ToggleHelp) => {
                    self.show_lyrics = false;
                    self.show_help = true;
                }
                Some(Action::PlayPause) => self.toggle_pause(),
                Some(Action::LyricsEarlier) => {
                    let uri = self.now_playing.as_ref().map(|t| t.uri.as_str()).unwrap_or("");
                    let off = crate::lyrics::adjust_song_offset(uri, -100, self.cfg.lyrics.offset_ms);
                    self.status = format!("Lyrics offset {:+} ms (this song)", off);
                }
                Some(Action::LyricsLater) => {
                    let uri = self.now_playing.as_ref().map(|t| t.uri.as_str()).unwrap_or("");
                    let off = crate::lyrics::adjust_song_offset(uri, 100, self.cfg.lyrics.offset_ms);
                    self.status = format!("Lyrics offset {:+} ms (this song)", off);
                }
                Some(Action::LyricsReset) => {
                    let uri = self.now_playing.as_ref().map(|t| t.uri.as_str()).unwrap_or("");
                    crate::lyrics::reset_song_offset(uri);
                    self.status = "Lyrics offset reset to default".into();
                }
                Some(Action::RefreshMeta) => {}
                _ => match key.code {
                    KeyCode::Esc => self.show_lyrics = false,
                    KeyCode::Char('f') => {
                        self.cfg.lyrics.font = self.cfg.lyrics.font.next();
                        self.save_cfg();
                    }
                    KeyCode::Char('c') => {
                        self.cfg.lyrics.case = self.cfg.lyrics.case.next();
                        self.save_cfg();
                    }
                    KeyCode::Char('w') => {
                        self.cfg.lyrics.whole_lines = !self.cfg.lyrics.whole_lines;
                        self.save_cfg();
                    }
                    KeyCode::Char('h') => {
                        self.cfg.lyrics.line_style = self.cfg.lyrics.line_style.next();
                        self.save_cfg();
                    }
                    KeyCode::Char('v') => {
                        self.cfg.lyrics.visualizer = !self.cfg.lyrics.visualizer;
                        self.save_cfg();
                    }
                    KeyCode::Char('s') => {
                        self.cfg.lyrics.show_source = !self.cfg.lyrics.show_source;
                        self.save_cfg();
                    }
                    KeyCode::Char('t') => {
                        self.cfg.lyrics.show_title = !self.cfg.lyrics.show_title;
                        self.save_cfg();
                    }
                    KeyCode::Char('<') => {
                        let uri = self.now_playing.as_ref().map(|t| t.uri.as_str()).unwrap_or("");
                        let off = crate::lyrics::adjust_song_offset(uri, -1000, self.cfg.lyrics.offset_ms);
                        self.status = format!("Lyrics offset {:+} ms (this song)", off);
                    }
                    KeyCode::Char('>') => {
                        let uri = self.now_playing.as_ref().map(|t| t.uri.as_str()).unwrap_or("");
                        let off = crate::lyrics::adjust_song_offset(uri, 1000, self.cfg.lyrics.offset_ms);
                        self.status = format!("Lyrics offset {:+} ms (this song)", off);
                    }
                    KeyCode::Char('r') => {
                        crate::lyrics::invalidate_cache();
                        if let Some(track) = self.now_playing.clone() {
                            let http = self.http.clone();
                            let cfg = self.cfg.clone();
                            let tx = tx.clone();
                            let req_id = self.play_request_id;
                            tokio::spawn(async move {
                                let lyrics = fetch_lyrics(&http, &track, &cfg.lyrics).await;
                                let _ = tx.send(Msg::Lyrics(lyrics, req_id));
                            });
                        }
                        self.status = "Refreshing lyrics…".into();
                    }
                    _ => {}
                },
            }
            return;
        }

        match action {
            Some(Action::Quit) => self.should_quit = true,
            Some(Action::ToggleHelp) => self.show_help = true,
            Some(Action::Search) => self.editing = true,
            Some(Action::ViewHome) => {
                self.view = View::Home;
                self.pane = Pane::List;
                self.status = "Home".into();
            }
            Some(Action::ViewDiscover) => {
                if self.cfg.ui.show_recommendations {
                    self.load_discovery(tx);
                } else {
                    self.status = "Spotify recommendations are disabled in settings".into();
                    self.status_error = true;
                }
            }
            Some(Action::ViewSearch) => {
                self.view = View::Search;
                self.pane = Pane::List;
                self.status = "Search results".into();
            }
            Some(Action::ViewPlaylists) => {
                self.view = View::Playlists;
                self.pane = Pane::List;
                self.status = "Playlists".into();
            }
            Some(Action::ViewQueue) => {
                self.pane = Pane::Queue;
                self.status = "Queue".into();
            }
            Some(Action::Tab) => {
                if self.view == View::Artist && self.pane == Pane::List {
                    self.artist_tab = !self.artist_tab;
                    self.status = if self.artist_tab { "Albums" } else { "Top tracks" }.into();
                } else {
                    self.pane = match self.pane {
                        Pane::List => Pane::Queue,
                        Pane::Queue => Pane::List,
                    };
                }
            }
            Some(Action::Down) => self.move_selection(1),
            Some(Action::Up) => self.move_selection(-1),
            Some(Action::Enter) => self.activate(tx),
            Some(Action::QueueAdd) => {
                if self.pane == Pane::List
                    && matches!(self.view, View::Search | View::PlaylistTracks | View::Album | View::Radio | View::Artist)
                    && !(self.view == View::Artist && self.artist_tab)
                {
                    if let Some(track) = self.selected_track() {
                        self.queue.push(track.clone());
                        self.status = format!("Queued: {}", track.name);
                        if self.queue_index.is_none() {
                            self.queue_index = Some(0);
                            self.play_current(tx);
                        }
                    }
                }
            }
            Some(Action::PlayPause) => self.toggle_pause(),
            Some(Action::Stop) => self.stop_playback(),
            Some(Action::Next) => self.play_next(tx),
            Some(Action::VolumeUp) => {
                self.player.set_volume(self.player.volume() + 0.05);
                self.cfg.volume = self.player.volume();
                self.status = format!("Volume {:.0}%", self.player.volume() * 100.0);
                self.save_cfg();
            }
            Some(Action::VolumeDown) => {
                self.player.set_volume(self.player.volume() - 0.05);
                self.cfg.volume = self.player.volume();
                self.status = format!("Volume {:.0}%", self.player.volume() * 100.0);
                self.save_cfg();
            }
            Some(Action::CycleSource) => {
                self.cfg.source = match self.cfg.source {
                    Source::Auto => Source::Deezer,
                    Source::Deezer => Source::Ytm,
                    Source::Ytm => Source::Preview,
                    Source::Preview => Source::Auto,
                };
                self.save_cfg();
                log::info!("source cycled to {} (queue_index={:?})", self.cfg.source, self.queue_index);
                if self.queue_index.is_some() {
                    self.status = format!("Source: {} — reloading track…", self.cfg.source);
                    self.play_current(tx);
                } else {
                    self.status = format!("Source: {}", self.cfg.source);
                }
            }
            Some(Action::CycleQuality) => {
                self.cfg.audio_quality = self.cfg.audio_quality.next();
                self.save_cfg();
                if self.queue_index.is_some() {
                    self.status = format!("Audio quality: {} — reloading track…", self.cfg.audio_quality);
                    self.play_current(tx);
                } else {
                    self.status = format!("Audio quality: {}", self.cfg.audio_quality);
                }
            }
            Some(Action::ToggleLyrics) => {
                self.show_lyrics = !self.show_lyrics;
            }
            Some(Action::Settings) => {
                self.show_settings = true;
            }
            Some(Action::ViewArtists) => {
                self.load_artists(tx);
            }
            Some(Action::ViewAlbums) => {
                self.load_albums(tx);
            }
            Some(Action::SongRadio) => {
                if let Some(track) = self.selected_track() {
                    self.open_radio(tx, track);
                } else if let Some(track) = self.now_playing.clone() {
                    self.open_radio(tx, track);
                }
            }
            Some(Action::OpenArtist) => {
                if let Some(uri) = self.selected_track().and_then(|t| t.artist_uris.into_iter().next()) {
                    self.open_artist(tx, uri);
                }
            }
            Some(Action::OpenAlbum) => {
                if let Some(uri) = self.selected_track().and_then(|t| t.album_uri) {
                    self.open_album(tx, uri);
                }
            }
            Some(Action::ToggleLike) => self.toggle_like(tx),
            Some(Action::CreatePlaylist) => {
                self.overlay = Some(Overlay::Text {
                    kind: TextPrompt::CreatePlaylist,
                    value: String::new(),
                });
            }
            Some(Action::RenamePlaylist) => {
                if let Some((name, _)) = self.playlists.get(self.selected()).cloned() {
                    self.overlay = Some(Overlay::Text {
                        kind: TextPrompt::RenamePlaylist,
                        value: name,
                    });
                }
            }
            Some(Action::DeletePlaylist) => {
                if let Some((name, uri)) = self.playlists.get(self.selected()).cloned() {
                    self.overlay = Some(Overlay::Confirm {
                        action: ConfirmAction::DeletePlaylist { name, uri },
                    });
                }
            }
            Some(Action::AddToPlaylist) => {
                if self.selected_track().is_some() {
                    self.overlay = Some(Overlay::Picker { selected: 0 });
                }
            }
            Some(Action::RemoveFromPlaylist) => self.remove_track(tx),
            Some(Action::ContextMenu) => self.open_menu(),
            Some(Action::RefreshMeta) => self.refresh_metadata(tx),
            Some(Action::CheckUpdates) => self.check_or_install_update(tx),
            Some(Action::LyricsEarlier) => {
                self.cfg.lyrics.offset_ms -= 100;
                self.save_cfg();
                self.status = format!("Lyrics offset {:+} ms", self.cfg.lyrics.offset_ms);
            }
            Some(Action::LyricsLater) => {
                self.cfg.lyrics.offset_ms += 100;
                self.save_cfg();
                self.status = format!("Lyrics offset {:+} ms", self.cfg.lyrics.offset_ms);
            }
            Some(Action::LyricsReset) => {
                self.cfg.lyrics.offset_ms = 0;
                self.save_cfg();
                self.status = "Lyrics offset reset".into();
            }
            None => {
                // Built-in conveniences that are not rebindable actions.
                match key.code {
                    KeyCode::Left if self.view == View::Discover && self.pane == Pane::List => {
                        self.switch_discover_section(-1);
                    }
                    KeyCode::Right if self.view == View::Discover && self.pane == Pane::List => {
                        self.switch_discover_section(1);
                    }
                    KeyCode::Char('[') if self.view == View::Discover => {
                        self.switch_discover_section(-1);
                    }
                    KeyCode::Char(']') if self.view == View::Discover => {
                        self.switch_discover_section(1);
                    }
                    KeyCode::Char('j') => self.move_selection(1),
                    KeyCode::Char('k') => self.move_selection(-1),
                    KeyCode::Char('=') => {
                        self.player.set_volume(self.player.volume() + 0.05);
                        self.cfg.volume = self.player.volume();
                        self.status = format!("Volume {:.0}%", self.player.volume() * 100.0);
                        self.save_cfg();
                    }
                    _ => {}
                }
            }
        }
    }
}

fn draw(f: &mut Frame, app: &mut App) {
    app.rects.screen = f.area();
    let colors = app.colors.clone();
    let show_status = app.cfg.ui.show_status_bar;
    let show_hint = app.cfg.ui.show_help_hint;

    let mut constraints = vec![Constraint::Min(6), Constraint::Length(4)];
    if show_status || show_hint {
        constraints.push(Constraint::Length(1));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.area());

    // Spotify-like three-column body: left library rail, main area, right sidebar.
    let main_pct = app.cfg.ui.layout_split.clamp(40, 85);
    let nav_pct = ((100 - main_pct) * 55 / 100).max(10);
    let right_pct = 100 - main_pct - nav_pct;
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(nav_pct),
            Constraint::Percentage(main_pct),
            Constraint::Percentage(right_pct),
        ])
        .split(chunks[0]);
    app.rects.nav = cols[0];
    app.rects.main = cols[1];
    app.rects.right = cols[2];

    draw_nav(f, app, cols[0]);
    draw_main(f, app, cols[1]);
    draw_right_sidebar(f, app, cols[2]);
    app.rects.player_bar = chunks[1];
    draw_player_bar(f, app, chunks[1]);

    if show_status || show_hint {
        let hints = if app.loading {
            "Loading…".to_string()
        } else {
            app.status.clone()
        };
        let text = if show_hint {
            format!(
                " {}   |   {} settings   {} lyrics   {} help   |   v{}",
                hints,
                app.cfg.keys.settings,
                app.cfg.keys.toggle_lyrics,
                app.cfg.keys.toggle_help,
                crate::config::version_with_commit()
            )
        } else {
            format!(" {hints}   |   v{}", crate::config::version_with_commit())
        };
        let status_color = if app.status_error { colors.error } else { colors.info };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(text, Style::default().fg(status_color)))),
            chunks[2],
        );
    }

    if let Some(overlay) = app.overlay.clone() {
        draw_overlay(f, app, &overlay);
    } else if app.show_settings {
        settings_ui::draw(
            f,
            &app.cfg,
            &app.settings,
            &colors,
            &app.status,
            app.status_error,
        );
    } else if app.show_lyrics {
        draw_lyrics(f, app);
    } else if app.show_help {
        draw_help(f, app);
    }
}

/// Left rail: brand + navigation shortcuts + scrollable playlist library.
fn draw_nav(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let mut nav_items: Vec<(Option<View>, String, &'static str)> = vec![
        (Some(View::Home), app.cfg.keys.view_home.clone(), "Home"),
    ];
    if app.cfg.ui.show_recommendations {
        nav_items.push((Some(View::Discover), app.cfg.keys.view_discover.clone(), "For You"));
    }
    nav_items.extend([
        (Some(View::Search), app.cfg.keys.search.clone(), "Search"),
        (Some(View::Playlists), app.cfg.keys.view_playlists.clone(), "Playlists"),
        (None, app.cfg.keys.view_queue.clone(), "Queue"),
        (Some(View::Artists), app.cfg.keys.view_artists.clone(), "Artists"),
        (Some(View::Albums), app.cfg.keys.view_albums.clone(), "Albums"),
    ]);
    let nav_height = (nav_items.len() + 4) as u16; // borders + brand + items + new-playlist button
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(nav_height), Constraint::Min(3)])
        .split(area);
    let mut lines = vec![Line::from(vec![
        Span::styled(
            " rustify ",
            Style::default()
                .fg(colors.on_accent)
                .bg(colors.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {}", ic.brand), Style::default().fg(colors.accent)),
    ])];
    app.rects.nav_len = nav_items.len().min(8);
    for (i, (view, key, label)) in nav_items.into_iter().enumerate() {
        let active = match view {
            Some(View::Discover) => app.pane == Pane::List && app.view == View::Discover,
            Some(v) => app.pane == Pane::List && (app.view == v || matches!(
                (v, app.view),
                (View::Playlists, View::PlaylistTracks)
                    | (View::Artists, View::Artist)
                    | (View::Albums, View::Album | View::Radio)
            )),
            None => app.pane == Pane::Queue,
        };
        let style = if active {
            Style::default().fg(colors.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.muted)
        };
        let key = crate::config::parse_key(&key)
            .map(crate::config::key_name)
            .unwrap_or(key);
        // Brand occupies inner row 0; nav items follow on rows 1..=N.
        app.rects.nav_menu[i] = Rect {
            x: parts[0].x.saturating_add(1),
            y: parts[0].y.saturating_add(2 + i as u16),
            width: parts[0].width.saturating_sub(2),
            height: 1,
        };
        app.rects.nav_views[i] = view;
        lines.push(Line::from(vec![
            Span::styled(format!(" {key:<6}"), Style::default().fg(colors.dim)),
            Span::styled(label, style),
        ]));
    }
    app.rects.btn_new_playlist = Rect {
        x: parts[0].x.saturating_add(1),
        y: parts[0].y.saturating_add(2 + app.rects.nav_len as u16),
        width: parts[0].width.saturating_sub(2),
        height: 1,
    };
    lines.push(Line::from(Span::styled(
        " + New playlist",
        Style::default().fg(colors.info).add_modifier(Modifier::BOLD),
    )));
    f.render_widget(
        Paragraph::new(lines).block(Block::default().borders(Borders::ALL).title(" Nav ")),
        parts[0],
    );

    let lib_block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" Library ({}) ", app.playlists.len()));
    let lib_inner = lib_block.inner(parts[1]);
    app.rects.nav_list = lib_inner;
    let items: Vec<ListItem> = app
        .playlists
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            let cover = if i == 0 { ic.liked } else { ic.playlist };
            let playing = app.playlist_name.eq(name) && app.now_playing.is_some();
            ListItem::new(Line::from(vec![
                Span::styled(
                    format!(" {cover} "),
                    Style::default().fg(if i == 0 { colors.highlight } else { colors.accent }),
                ),
                Span::styled(
                    truncate(name, lib_inner.width.saturating_sub(6) as usize),
                    Style::default().fg(if playing { colors.accent } else { colors.fg }),
                ),
            ]))
        })
        .collect();
    let list = List::new(items)
        .block(lib_block)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    f.render_stateful_widget(list, parts[1], &mut app.nav_state);
}

/// Center column: top search bar, view chips, and the active view's content.
fn draw_main(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Length(1), Constraint::Min(3)])
        .split(area);

    let input_style = if app.editing {
        Style::default().fg(colors.info).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(colors.muted)
    };
    let search_key = app.cfg.keys.search.clone();
    let search = Paragraph::new(Line::from(vec![
        Span::styled(format!(" {}  ", ic.search), input_style),
        Span::styled(&app.input, Style::default().fg(colors.fg)),
        if app.editing {
            Span::styled("█", Style::default().fg(colors.info))
        } else {
            Span::styled(
                format!("  What do you want to play?   ({search_key})"),
                Style::default().fg(colors.dim),
            )
        },
    ]))
    .block(Block::default().borders(Borders::ALL));
    app.rects.search = parts[0];
    f.render_widget(search, parts[0]);

    // Filter / view chips, with exact clickable rects.
    let mut chips: Vec<(&'static str, bool, ChipTarget)> = vec![
        ("All", app.view == View::Home && app.pane == Pane::List, ChipTarget::Home),
    ];
    if app.cfg.ui.show_recommendations {
        chips.push(("For You", app.view == View::Discover && app.pane == Pane::List, ChipTarget::Discover));
    }
    chips.push(("Search", app.view == View::Search && app.pane == Pane::List, ChipTarget::Search));
    chips.push(("Playlists", app.view == View::Playlists, ChipTarget::Playlists));
    chips.push(("Queue", app.pane == Pane::Queue, ChipTarget::Queue));
    let mut spans = vec![Span::raw(" ")];
    let mut x = parts[1].x.saturating_add(1);
    app.rects.chip_len = chips.len().min(5);
    for (i, (label, active, target)) in chips.into_iter().enumerate() {
        let text = format!(" {label} ");
        let w = text.len() as u16;
        app.rects.chips[i] = Rect { x, y: parts[1].y, width: w, height: 1 };
        app.rects.chip_targets[i] = target;
        spans.push(Span::styled(
            text,
            if active {
                Style::default().fg(colors.on_accent).bg(colors.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(colors.dim).bg(colors.bar_bg)
            },
        ));
        spans.push(Span::raw(" "));
        x = x.saturating_add(w.saturating_add(1));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), parts[1]);

    let content_block = Block::default().padding(ratatui::widgets::Padding::horizontal(1));
    let content = content_block.inner(parts[2]);
    app.rects.main_rows = content;
    app.rects.home_grid = Rect::default();
    app.rects.discover_tab_len = 0;
    f.render_widget(content_block, parts[2]);

    if app.pane == Pane::Queue {
        draw_queue_view(f, app, content);
    } else {
        match app.view {
            View::Home => draw_home(f, app, content),
            View::Discover => draw_discover(f, app, content),
            View::Playlists => draw_playlists_view(f, app, content),
            View::Artists => {
                let title = format!(" Followed Artists ({}) ", app.artists.len());
                let items = app.artists.clone();
                draw_collection_view(f, app, content, &title, &items, false);
            }
            View::Albums => {
                let title = format!(" Saved Albums ({}) ", app.albums.len());
                let items = app.albums.clone();
                draw_collection_view(f, app, content, &title, &items, false);
            }
            View::Artist => {
                if app.artist_tab {
                    let title = format!(" {} — Albums ", app.detail_title);
                    let items = app
                        .artist_view
                        .as_ref()
                        .map(|v| v.albums.clone())
                        .unwrap_or_default();
                    draw_collection_view(f, app, content, &title, &items, true);
                } else {
                    let title = format!(" {} — Top Tracks (Tab for albums) ", app.detail_title);
                    draw_header_line(f, app, content, &title);
                    let rows = list_body(content);
                    app.rects.main_rows = rows;
                    draw_tracks_list(f, app, rows);
                }
            }
            View::Album | View::Radio | View::Search | View::PlaylistTracks => {
                let title = if app.view == View::Radio || app.view == View::Album {
                    format!(" {} ({} tracks) ", app.detail_title, app.tracks.len())
                } else if app.view == View::Search {
                    format!(" Spotify search ({}) ", app.search_entries.len())
                } else {
                    format!(" {} ({}) ", app.playlist_name, app.tracks.len())
                };
                draw_header_line(f, app, content, &title);
                let rows = list_body(content);
                app.rects.main_rows = rows;
                if app.view == View::Search {
                    draw_search_results(f, app, rows);
                } else {
                    draw_tracks_list(f, app, rows);
                }
            }
        }
    }
}

fn truncate(s: &str, max: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max {
        s.to_string()
    } else if max <= 1 {
        "…".to_string()
    } else {
        format!("{}…", chars[..max - 1].iter().collect::<String>())
    }
}

/// Spotify-inspired Home view: quick-access playlist cards plus a "Getting started" panel.
fn draw_home(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    if area.height == 0 || area.width == 0 {
        return;
    }
    let header = Line::from(vec![
        Span::styled("Good ", Style::default().fg(colors.fg)),
        Span::styled("evening", Style::default().fg(colors.accent).add_modifier(Modifier::BOLD)),
        Span::styled("  —  Quick access", Style::default().fg(colors.muted)),
        Span::styled(
            format!("   + New playlist ({})", app.cfg.keys.create_playlist),
            Style::default().fg(colors.info),
        ),
    ]);
    f.render_widget(Paragraph::new(header), Rect { x: area.x, y: area.y, width: area.width, height: 1 });
    let grid_area = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(1),
    };
    app.rects.home_grid = grid_area;

    let cols = App::home_grid_columns(grid_area.width).max(1);
    let card_h = 4u16;
    let max_cards = ((grid_area.height / card_h) as usize * cols).min(2 * cols);
    let count = app.playlists.len().min(max_cards);
    let card_w = grid_area.width / cols as u16;
    let selected = app.list_state.selected().unwrap_or(0);
    let palette = [colors.accent, colors.highlight, colors.info, colors.muted, colors.bar_bg];

    for idx in 0..count {
        let col = (idx % cols) as u16;
        let row = (idx / cols) as u16;
        let card = Rect {
            x: grid_area.x.saturating_add(col.saturating_mul(card_w)),
            y: grid_area.y.saturating_add(row.saturating_mul(card_h)),
            width: card_w.saturating_sub(1),
            height: card_h,
        };
        if card.width < 6 || card.height < 2 {
            continue;
        }
        let (name, _) = &app.playlists[idx];
        let active = idx == selected;
        let tile_color = if idx == 0 { colors.highlight } else { palette[(idx + 1) % palette.len()] };
        let bg = if active { colors.bar_bg } else { Color::Reset };
        let cover = Line::from(vec![
            Span::styled(
                format!(" {:>3} ", if idx == 0 { ic.liked } else { ic.playlist }),
                Style::default().fg(colors.on_accent).bg(tile_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {}", truncate(name, card.width.saturating_sub(8) as usize)),
                Style::default().fg(if active { colors.accent } else { colors.fg }).bg(bg),
            ),
        ]);
        let sub = Line::from(Span::styled(
            format!("  Playlist {}", idx + 1),
            Style::default().fg(colors.dim).bg(bg),
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(if active {
                Style::default().fg(colors.accent)
            } else {
                Style::default().fg(colors.dim)
            });
        let inner = block.inner(card);
        f.render_widget(block, card);
        f.render_widget(Paragraph::new(vec![cover, sub]), inner);
    }

    // "Getting started" card below the grid, like Spotify's onboarding card.
    let grid_rows = (count.div_ceil(cols)) as u16;
    let tips_y = grid_area.y.saturating_add(grid_rows.saturating_mul(card_h)).saturating_add(1);
    if tips_y + 2 <= grid_area.y.saturating_add(grid_area.height) {
        let tips = Rect {
            x: grid_area.x,
            y: tips_y,
            width: grid_area.width,
            height: (grid_area.y.saturating_add(grid_area.height) - tips_y).min(5),
        };
        let text = vec![
            Line::from(Span::styled(
                "  Getting started with rustify",
                Style::default().fg(colors.fg).add_modifier(Modifier::BOLD),
            )),
            Line::from(Span::styled(
                "  Click a card or row to play  ·  Enter to open  ·  a to queue",
                Style::default().fg(colors.muted),
            )),
            Line::from(Span::styled(
                "  l lyrics  ·  Q quality  ·  S settings  ·  ? full keybindings",
                Style::default().fg(colors.dim),
            )),
        ];
        let card = Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(colors.dim))
            .title(" Tips ");
        f.render_widget(Paragraph::new(text).block(card), tips);
    }
}

/// Spotify's "For You" view: Made For You (Daily Mixes), Your top mixes, etc.
fn draw_discover(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    if area.height == 0 || area.width == 0 {
        return;
    }
    let header = Line::from(vec![
        Span::styled(
            format!(" {}", app.discovery.greeting),
            Style::default().fg(colors.fg).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" — For You", Style::default().fg(colors.accent).add_modifier(Modifier::BOLD)),
        Span::styled("  (←/→ switch sections · click a mix to open)", Style::default().fg(colors.muted)),
    ]);
    f.render_widget(header, Rect { x: area.x, y: area.y, width: area.width, height: 1 });

    // Horizontal section tabs ("Made For You", "Your top mixes", ...).
    let tabs_y = area.y.saturating_add(1);
    let mut spans = vec![Span::raw(" ")];
    let mut x = area.x.saturating_add(1);
    let max_tabs = app.discovery.sections.len().min(app.rects.discover_tabs.len());
    app.rects.discover_tab_len = 0;
    for (i, s) in app.discovery.sections.iter().take(max_tabs).enumerate() {
        let label = format!(" {} ", truncate(&s.title, 22));
        let w = label.chars().count() as u16;
        if x.saturating_add(w) > area.x.saturating_add(area.width) {
            break;
        }
        let active = i == app.discover_section;
        app.rects.discover_tabs[i] = Rect { x, y: tabs_y, width: w, height: 1 };
        app.rects.discover_tab_len = i + 1;
        spans.push(Span::styled(
            label,
            if active {
                Style::default().fg(colors.on_accent).bg(colors.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(colors.dim).bg(colors.bar_bg)
            },
        ));
        spans.push(Span::raw(" "));
        x = x.saturating_add(w.saturating_add(1));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), Rect { x: area.x, y: tabs_y, width: area.width, height: 1 });

    let grid_area = Rect {
        x: area.x,
        y: area.y.saturating_add(2),
        width: area.width,
        height: area.height.saturating_sub(2),
    };
    app.rects.home_grid = grid_area;
    let Some(section) = app.discovery.sections.get(app.discover_section) else {
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " No recommendations available — check your Spotify connection.",
                Style::default().fg(colors.muted),
            ))),
            grid_area,
        );
        return;
    };
    let cols = App::home_grid_columns(grid_area.width).max(1);
    let card_h = 4u16;
    let max_cards = ((grid_area.height / card_h) as usize * cols).min(section.items.len());
    let card_w = grid_area.width / cols as u16;
    let selected = app.discover_selected;
    let palette = [colors.accent, colors.highlight, colors.info, colors.muted, colors.bar_bg];

    for idx in 0..max_cards {
        let col = (idx % cols) as u16;
        let row = (idx / cols) as u16;
        let card = Rect {
            x: grid_area.x.saturating_add(col.saturating_mul(card_w)),
            y: grid_area.y.saturating_add(row.saturating_mul(card_h)),
            width: card_w.saturating_sub(1),
            height: card_h,
        };
        if card.width < 6 || card.height < 2 {
            continue;
        }
        let item = &section.items[idx];
        let active = idx == selected;
        let tile_color = palette[idx % palette.len()];
        let bg = if active { colors.bar_bg } else { Color::Reset };
        let icon = ic.playlist;
        let cover = Line::from(vec![
            Span::styled(
                format!(" {:>3} ", icon),
                Style::default().fg(colors.on_accent).bg(tile_color).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" {}", truncate(&item.name, card.width.saturating_sub(8) as usize)),
                Style::default().fg(if active { colors.accent } else { colors.fg }).bg(bg),
            ),
        ]);
        let kind = if item.uri.starts_with("spotify:artist:") {
            "Artist"
        } else if item.uri.starts_with("spotify:album:") {
            "Album"
        } else {
            "Mix / Playlist"
        };
        let sub = Line::from(Span::styled(
            format!("  {kind}"),
            Style::default().fg(colors.dim).bg(bg),
        ));
        let block = Block::default()
            .borders(Borders::ALL)
            .border_style(if active {
                Style::default().fg(colors.accent)
            } else {
                Style::default().fg(colors.dim)
            });
        let inner = block.inner(card);
        f.render_widget(block, card);
        f.render_widget(Paragraph::new(vec![cover, sub]), inner);
    }
}

fn draw_playlists_view(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let rows = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(1),
    };
    app.rects.main_rows = rows;
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" Playlists ({})  —  + New playlist ({}) ", app.playlists.len(), app.cfg.keys.create_playlist),
            Style::default().fg(colors.accent).add_modifier(Modifier::BOLD),
        ))),
        Rect { x: area.x, y: area.y, width: area.width, height: 1 },
    );
    let items: Vec<ListItem> = app
        .playlists
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {:>2}. ", i + 1), Style::default().fg(colors.dim)),
                Span::styled(
                    format!("{:<3} ", if i == 0 { ic.liked } else { ic.playlist }),
                    Style::default().fg(if i == 0 { colors.highlight } else { colors.accent }),
                ),
                Span::styled(name.clone(), Style::default().fg(colors.fg)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    f.render_stateful_widget(list, rows, &mut app.list_state);
}

fn list_body(area: Rect) -> Rect {
    Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(1),
    }
}

fn draw_header_line(f: &mut Frame, app: &App, area: Rect, title: &str) {
    let colors = app.colors.clone();
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            title,
            Style::default().fg(colors.accent).add_modifier(Modifier::BOLD),
        ))),
        Rect { x: area.x, y: area.y, width: area.width, height: 1 },
    );
}

/// Generic (name, uri) collection list: followed artists, saved albums, artist albums.
fn draw_collection_view(
    f: &mut Frame,
    app: &mut App,
    area: Rect,
    title: &str,
    items: &[(String, String)],
    use_artist_state: bool,
) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    draw_header_line(f, app, area, title);
    let rows = list_body(area);
    app.rects.main_rows = rows;
    let list_items: Vec<ListItem> = items
        .iter()
        .enumerate()
        .map(|(i, (name, _))| {
            ListItem::new(Line::from(vec![
                Span::styled(format!(" {:>2}. ", i + 1), Style::default().fg(colors.dim)),
                Span::styled(format!("{} ", ic.playlist), Style::default().fg(colors.accent)),
                Span::styled(name.clone(), Style::default().fg(colors.fg)),
            ]))
        })
        .collect();
    let list = List::new(list_items)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    if use_artist_state {
        f.render_stateful_widget(list, rows, &mut app.artist_albums_state);
    } else {
        f.render_stateful_widget(list, rows, &mut app.list_state);
    }
}

fn draw_tracks_list(f: &mut Frame, app: &mut App, inner: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let usable = inner.width.saturating_sub(4) as usize;
    let col1 = (usable * 36 / 100).max(8);
    let col2 = (usable * 28 / 100).max(6);
    let col3 = usable.saturating_sub(col1).saturating_sub(col2);
    let items: Vec<ListItem> = app
        .tracks
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let playing = app.now_playing.as_ref().is_some_and(|np| np.uri == t.uri);
            let liked = app.liked.contains(&t.uri);
            let marker = if playing { format!("{} ", ic.playing) } else { "  ".into() };
            let badge = if liked { format!(" {}", ic.liked) } else { String::new() };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:>3} ", i + 1), Style::default().fg(colors.dim)),
                Span::styled(marker, Style::default().fg(colors.accent)),
                Span::styled(
                    truncate(&t.name, col1.saturating_sub(3 + badge.chars().count())),
                    Style::default().fg(if playing { colors.accent } else { colors.fg })
                        .add_modifier(if playing { Modifier::BOLD } else { Modifier::empty() }),
                ),
                Span::styled(badge, Style::default().fg(colors.highlight)),
                Span::styled(format!("  {}", truncate(&t.artist(), col2)), Style::default().fg(colors.muted)),
                Span::styled(format!("  {}", truncate(&t.album, col3)), Style::default().fg(colors.dim)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    f.render_stateful_widget(list, inner, &mut app.list_state);
}

/// Unified search list: songs, artists, and playlists grouped under headings.
fn draw_search_results(f: &mut Frame, app: &mut App, inner: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let width = inner.width.saturating_sub(4) as usize;
    let items: Vec<ListItem> = app
        .search_entries
        .iter()
        .map(|entry| match entry {
            SearchEntry::Section(title) => ListItem::new(Line::from(Span::styled(
                format!(" {title} "),
                Style::default()
                    .fg(colors.accent)
                    .add_modifier(Modifier::BOLD),
            ))),
            SearchEntry::Track(t) => {
                let playing = app.now_playing.as_ref().is_some_and(|np| np.uri == t.uri);
                let liked = app.liked.contains(&t.uri);
                let marker = if playing {
                    format!("{} ", ic.playing)
                } else {
                    "  ".into()
                };
                let badge = if liked {
                    format!(" {}", ic.liked)
                } else {
                    String::new()
                };
                let name = truncate(&t.name, width.saturating_sub(30 + badge.chars().count()));
                ListItem::new(Line::from(vec![
                    Span::styled("    ", Style::default()),
                    Span::styled(marker, Style::default().fg(colors.accent)),
                    Span::styled(
                        name,
                        Style::default()
                            .fg(if playing { colors.accent } else { colors.fg })
                            .add_modifier(if playing {
                                Modifier::BOLD
                            } else {
                                Modifier::empty()
                            }),
                    ),
                    Span::styled(badge, Style::default().fg(colors.highlight)),
                    Span::styled(format!("  — {}", truncate(&t.artist(), width / 3)), Style::default().fg(colors.muted)),
                ]))
            }
            SearchEntry::Artist(name, _) => {
                let text = truncate(name, width.saturating_sub(12));
                ListItem::new(Line::from(vec![
                    Span::styled(format!(" {}  ", ic.search), Style::default().fg(colors.accent)),
                    Span::styled(text, Style::default().fg(colors.fg)),
                    Span::styled("  artist", Style::default().fg(colors.dim)),
                ]))
            }
            SearchEntry::Playlist(name, _) => {
                let text = truncate(name, width.saturating_sub(12));
                ListItem::new(Line::from(vec![
                    Span::styled(format!(" {}  ", ic.playlist), Style::default().fg(colors.highlight)),
                    Span::styled(text, Style::default().fg(colors.fg)),
                    Span::styled("  playlist", Style::default().fg(colors.dim)),
                ]))
            }
        })
        .collect();
    let list = List::new(items)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    f.render_stateful_widget(list, inner, &mut app.list_state);
}

fn draw_queue_view(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let rows = Rect {
        x: area.x,
        y: area.y.saturating_add(1),
        width: area.width,
        height: area.height.saturating_sub(1),
    };
    app.rects.main_rows = rows;
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            format!(" Queue ({}) ", app.queue.len()),
            Style::default().fg(colors.accent).add_modifier(Modifier::BOLD),
        ))),
        Rect { x: area.x, y: area.y, width: area.width, height: 1 },
    );
    let items: Vec<ListItem> = app
        .queue
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let marker = if app.queue_index == Some(i) {
                format!("{} ", ic.playing)
            } else {
                "  ".into()
            };
            ListItem::new(Line::from(vec![
                Span::styled(format!("{:>3} ", i + 1), Style::default().fg(colors.dim)),
                Span::styled(marker, Style::default().fg(colors.accent)),
                Span::styled(truncate(&t.name, area.width.saturating_sub(18) as usize), Style::default().fg(colors.fg)),
                Span::styled(format!(" — {}", t.artist()), Style::default().fg(colors.muted)),
            ]))
        })
        .collect();
    let list = List::new(items)
        .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
        .highlight_symbol(format!("{} ", ic.selected));
    f.render_stateful_widget(list, rows, &mut app.queue_state);
}

/// Right sidebar: stylized "cover art", track details, and live lyrics preview.
fn draw_right_sidebar(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(12), Constraint::Min(4)])
        .split(area);

    let np_block = Block::default().borders(Borders::ALL).title(" Now Playing ");
    let np = np_block.inner(parts[0]);
    f.render_widget(np_block, parts[0]);

    let mut rows: Vec<Line> = Vec::new();
    if let Some(track) = &app.now_playing {
        // Stylized block-letter cover art from the track's first word.
        let word = track.name.split_whitespace().next().unwrap_or(ic.brand);
        let glyph_rows = block_font::render(word, Style::default().fg(colors.accent));
        let width = np.width.max(1) as usize;
        for r in glyph_rows {
            let content = r.spans.first().map(|s| s.content.as_ref()).unwrap_or("");
            let clipped: String = content.chars().take(width).collect();
            rows.push(Line::from(Span::styled(clipped, Style::default().fg(colors.accent))));
        }
        while rows.len() < 4 {
            rows.push(Line::raw(""));
        }
        rows.push(Line::from(Span::styled(
            truncate(&track.name, width),
            Style::default().fg(colors.fg).add_modifier(Modifier::BOLD),
        )));
        rows.push(Line::from(Span::styled(
            truncate(&track.artist(), width),
            Style::default().fg(colors.muted),
        )));
        rows.push(Line::from(Span::styled(
            format!(" {} · {} ", app.cfg.source, app.cfg.audio_quality),
            Style::default().fg(colors.info),
        )));
    } else {
        rows.push(Line::from(Span::styled(
            " Nothing playing",
            Style::default().fg(colors.dim),
        )));
    }
    let para = Paragraph::new(rows).alignment(Alignment::Center);
    f.render_widget(para, np);

    // Lyrics preview card (click to open full lyrics view).
    let lyr_block = Block::default()
        .borders(Borders::ALL)
        .title(" Lyrics preview ")
        .border_style(Style::default().fg(colors.dim));
    let lyr_inner = lyr_block.inner(parts[1]);
    app.rects.lyrics_preview = lyr_inner;
    f.render_widget(lyr_block, parts[1]);

    let mut preview: Vec<Line> = Vec::new();
    let width = lyr_inner.width.max(1) as usize;
    match &app.lyrics {
        None => preview.push(Line::from(Span::styled(
            if app.cfg.lyrics.enabled { "Loading lyrics…" } else { "Lyrics disabled" },
            Style::default().fg(colors.dim),
        ))),
        Some(lyrics) if lyrics.lines.is_empty() => preview.push(Line::from(Span::styled(
            "No lyrics found",
            Style::default().fg(colors.dim),
        ))),
        Some(lyrics) => {
            let pos_ms = (app.player.position().as_millis() as i64 + app.cfg.lyrics.offset_ms).max(0) as u64;
            let active = lyrics.active_index(pos_ms).unwrap_or(0);
            let ctx = (lyr_inner.height.max(1) as usize / 3).min(3);
            let start = active.saturating_sub(ctx);
            let end = (active + ctx + 1).min(lyrics.lines.len());
            for idx in start..end {
                let line = &lyrics.lines[idx];
                let text = app.cfg.lyrics.case.apply(&line.text);
                let style = if idx == active {
                    Style::default()
                        .fg(colors.highlight)
                        .bg(colors.bar_bg)
                        .add_modifier(Modifier::BOLD)
                } else if idx < active {
                    Style::default().fg(colors.dim).bg(colors.bar_bg)
                } else {
                    Style::default().fg(colors.muted).bg(colors.bar_bg)
                };
                preview.push(Line::from(Span::styled(truncate(&text, width), style)));
            }
        }
    }
    f.render_widget(
        Paragraph::new(preview)
            .alignment(Alignment::Center)
            .style(Style::default().bg(colors.bar_bg)),
        lyr_inner,
    );
}

/// Bottom full-width player bar modeled on Spotify: a "Playing" label,
/// two-line title/artist, centered transport controls, right utilities with a
/// clickable volume slider, and a thin progress bar with the time at the fill.
fn draw_player_bar(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let ic = *icons::icons();
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(area);

    // Row 0: section label.
    let heading = if app.player.is_paused() && app.now_playing.is_some() {
        " Paused"
    } else {
        " Playing"
    };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(heading, Style::default().fg(colors.dim)))),
        parts[0],
    );

    let (title, artist, ratio, pos_s, total_s) = match &app.now_playing {
        Some(track) => {
            let pos = app.player.position();
            let total = track.duration_ms.max(1) as u64;
            (
                track.name.clone(),
                track.artist(),
                (pos.as_millis() as f64 / total as f64).clamp(0.0, 1.0),
                format!("{:02}:{:02}", pos.as_secs() / 60, pos.as_secs() % 60),
                format!("{:02}:{:02}", total / 60_000, (total / 1000) % 60),
            )
        }
        None => (
            "Nothing playing".into(),
            String::new(),
            0.0,
            "00:00".into(),
            "00:00".into(),
        ),
    };

    // Row 1: title + badge | transport | utility buttons.
    let left_w = (area.width * 32 / 100).max(16);
    let right_w = (area.width * 30 / 100).max(23);
    let center_w = area.width.saturating_sub(left_w).saturating_sub(right_w);
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Length(left_w),
            Constraint::Length(center_w),
            Constraint::Length(right_w),
        ])
        .split(parts[1]);

    let badge = if app
        .now_playing
        .as_ref()
        .is_some_and(|t| app.liked.contains(&t.uri))
    {
        format!(" {}", ic.liked)
    } else {
        String::new()
    };
    let title_line = Line::from(vec![
        Span::styled(
            truncate(&title, left_w.saturating_sub(badge.chars().count() as u16 + 2) as usize),
            Style::default().fg(colors.fg).add_modifier(Modifier::BOLD),
        ),
        Span::styled(badge, Style::default().fg(colors.highlight)),
    ]);
    f.render_widget(Paragraph::new(title_line), cols[0]);

    let toggle = if app.player.is_paused() { ic.play } else { ic.pause };
    let (buttons, line) = transport_buttons(
        cols[1],
        ic.prev,
        toggle,
        ic.next,
        colors.accent,
        colors.on_accent,
        colors.muted,
    );
    [app.rects.btn_prev, app.rects.btn_play, app.rects.btn_next] = buttons;
    f.render_widget(Paragraph::new(line), cols[1]);

    let utils = [("L", "lyrics"), ("Q", "queue"), ("S", "settings"), ("?", "help")];
    let util_w = 5u16;
    let util_gap = 1u16;
    let util_total = util_w * utils.len() as u16 + util_gap * (utils.len() as u16 - 1);
    let util_x = cols[2].x.saturating_add(cols[2].width.saturating_sub(util_total));
    let util_pad = util_x.saturating_sub(cols[2].x) as usize;
    let mut util_spans = vec![Span::raw(" ".repeat(util_pad))];
    for (i, (key, _)) in utils.iter().enumerate() {
        let rect = Rect {
            x: util_x.saturating_add(i as u16 * (util_w + util_gap)),
            y: parts[1].y,
            width: util_w,
            height: 1,
        };
        match i {
            0 => app.rects.btn_lyrics = rect,
            1 => app.rects.btn_queue = rect,
            2 => app.rects.btn_settings = rect,
            _ => app.rects.btn_help = rect,
        }
        util_spans.push(Span::styled(
            format!("[{key}]"),
            Style::default().fg(if i == 0 { colors.info } else { colors.muted }),
        ));
        if i + 1 < utils.len() {
            util_spans.push(Span::raw(" "));
        }
    }
    f.render_widget(Paragraph::new(Line::from(util_spans)), cols[2]);

    // Row 2: artist on the left; source/quality + clickable volume bar on the right.
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(&artist, left_w.saturating_sub(2) as usize),
            Style::default().fg(colors.muted),
        ))),
        Rect { x: parts[2].x.saturating_add(1), y: parts[2].y, width: left_w.saturating_sub(1), height: 1 },
    );
    let vol_slots = 10u16;
    let vol_box_w = vol_slots + 2;
    let info = format!(" {} / {} ", app.cfg.source, app.cfg.audio_quality);
    let right_end = parts[2].x.saturating_add(parts[2].width);
    let vol_x = right_end.saturating_sub(vol_box_w);
    let info_x = vol_x.saturating_sub(info.len() as u16);
    let info_pad = info_x.saturating_sub(parts[2].x) as usize;
    let filled = (app.player.volume().clamp(0.0, 1.0) * vol_slots as f32).round() as u16;
    let vol_line = Line::from(vec![
        Span::raw(" ".repeat(info_pad)),
        Span::styled(info, Style::default().fg(colors.dim)),
        Span::styled("[", Style::default().fg(colors.dim)),
        Span::styled("=".repeat(filled as usize), Style::default().fg(colors.accent)),
        Span::styled("-".repeat((vol_slots - filled) as usize), Style::default().fg(colors.dim)),
        Span::styled("]", Style::default().fg(colors.dim)),
    ]);
    app.rects.volume_slider = Rect {
        x: vol_x.saturating_add(1),
        y: parts[2].y,
        width: vol_slots,
        height: 1,
    };
    f.render_widget(Paragraph::new(vol_line), parts[2]);

    // Row 3: full-width progress bar with the time right after the fill.
    app.rects.gauge = parts[3];
    let width = parts[3].width as usize;
    let time = format!(" {pos_s} / {total_s} ");
    let filled = ((ratio * width as f64).round() as usize).min(width.saturating_sub(time.len()));
    let used = filled + time.len();
    let mut spans = Vec::new();
    if filled > 0 {
        spans.push(Span::styled(
            " ".repeat(filled),
            Style::default().bg(colors.accent),
        ));
    }
    spans.push(Span::styled(
        time,
        Style::default().fg(colors.fg).bg(colors.bar_bg),
    ));
    if used < width {
        spans.push(Span::styled(
            " ".repeat(width - used),
            Style::default().bg(colors.bar_bg),
        ));
    }
    f.render_widget(Paragraph::new(Line::from(spans)), parts[3]);
}

/// Key name stored in the config when rebinding an action. Single characters
/// keep their case (so `s` and `S` remain distinct), named keys are lowercase.
fn rebind_name(code: KeyCode) -> String {
    match code {
        KeyCode::Char(c) => c.to_string(),
        other => key_name(other).to_ascii_lowercase(),
    }
}

fn center_rows(mut rows: Vec<Line<'static>>, height: u16) -> Vec<Line<'static>> {
    let extra = height.saturating_sub(rows.len() as u16);
    let top = extra / 2;
    let mut out = vec![Line::raw(""); top as usize];
    out.append(&mut rows);
    out.resize(height as usize, Line::raw(""));
    out
}

/// Terminal-lyrics style full-screen lyrics view: giant half-block word-synced
/// letters, dim context lines, cava-style spectrum bars, and a quiet status line.
fn draw_lyrics(f: &mut Frame, app: &mut App) {
    let colors = app.colors.clone();
    let cfg = app.cfg.clone();
    let settings = &cfg.lyrics;
    let area = f.area();
    f.render_widget(Clear, area);
    let Some(track) = &app.now_playing else {
        f.render_widget(
            Paragraph::new("No track playing").block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(" Lyrics (Esc to close) "),
            ),
            area,
        );
        return;
    };
    let inner = area;
    let status_h = 1u16;
    let viz_h = if settings.visualizer { 4u16.min(inner.height / 5) } else { 0 };
    let text_area = Rect {
        x: inner.x,
        y: inner.y,
        width: inner.width,
        height: inner.height.saturating_sub(status_h + viz_h),
    };

    let offset_ms = crate::lyrics::effective_offset(&track.uri, settings.offset_ms);
    let pos_ms = (app.player.position().as_millis() as i64 + offset_ms).max(0) as u64;
    let active_style = Style::default().fg(colors.highlight).add_modifier(Modifier::BOLD);
    let sung_style = Style::default().fg(colors.highlight);
    let dim_style = Style::default().fg(colors.dim);

    let mut giant: Vec<(String, Style)> = Vec::new();
    let mut context_above: Vec<String> = Vec::new();
    let mut context_below: Vec<String> = Vec::new();

    match &app.lyrics {
        None => giant.push((
            if settings.enabled { "Loading lyrics…" } else { "Lyrics disabled" }.into(),
            dim_style,
        )),
        Some(lyrics) if lyrics.lines.is_empty() => {
            giant.push(("No lyrics found".into(), Style::default().fg(colors.error)));
        }
        Some(lyrics) => {
            let active = lyrics.active_index(pos_ms).unwrap_or(0);
            let line = &lyrics.lines[active];
            let ctx = settings.context_lines as usize;
            context_above = lyrics.lines[active.saturating_sub(ctx)..active]
                .iter()
                .map(|l| settings.case.apply(&l.text))
                .collect();
            context_below = lyrics.lines[(active + 1)..(active + 1 + ctx).min(lyrics.lines.len())]
                .iter()
                .map(|l| settings.case.apply(&l.text))
                .collect();

            let active_word = lyrics.active_word(active, pos_ms);
            let has_words = !line.words.is_empty();

            if !settings.whole_lines && has_words {
                // Word-by-word: the sung word is the giant block text, and the
                // upcoming word is shown dim beside it.
                let wi = active_word.unwrap_or(0);
                let cur = settings.case.apply(&line.words[wi].text);
                giant.push((cur, active_style));
                if let Some(next) = line.words.get(wi + 1) {
                    giant.push((" ".into(), dim_style));
                    giant.push((settings.case.apply(&next.text), dim_style));
                }
            } else if settings.whole_lines && has_words && settings.line_style != LineStyle::Plain {
                // Whole line with per-word progress styling, matching
                // terminal-lyrics' highlight / reveal / brighten modes.
                for (wi, word) in line.words.iter().enumerate() {
                    let sung = active_word.is_some_and(|aw| wi <= aw);
                    match settings.line_style {
                        LineStyle::Highlight => {
                            let style = if Some(wi) == active_word {
                                Style::default().fg(colors.info).add_modifier(Modifier::BOLD)
                            } else if sung {
                                sung_style
                            } else {
                                dim_style
                            };
                            giant.push((settings.case.apply(&word.text), style));
                            giant.push((" ".into(), Style::default()));
                        }
                        LineStyle::Reveal => {
                            // Upcoming words pop in one at a time as they're sung.
                            if sung {
                                giant.push((settings.case.apply(&word.text), active_style));
                                giant.push((" ".into(), Style::default()));
                            }
                        }
                        LineStyle::Brighten => {
                            // The whole line starts faint and each word lights up.
                            giant.push((
                                settings.case.apply(&word.text),
                                if sung { active_style } else { dim_style },
                            ));
                            giant.push((" ".into(), Style::default()));
                        }
                        LineStyle::Plain => {}
                    }
                }
            } else {
                giant.push((settings.case.apply(&line.text), active_style));
            }
        }
    }

    // Context lines (dim, small) above and below the giant words.
    let mut rows: Vec<Line> = Vec::new();
    let max_chars = text_area.width.max(1) as usize;
    for text in context_above {
        rows.push(Line::from(Span::styled(
            truncate(&text, max_chars),
            dim_style,
        )));
    }

    match settings.font {
        LyricsFont::Block => {
            // 6 terminal cells per character (5px + 1 spacing); wrap if too wide.
            let max_per_row = (max_chars / 6).max(1);
            for chunk in wrap_block_chunks(&giant, max_per_row) {
                for row in block_font::render_spans(&chunk) {
                    rows.push(row);
                }
            }
        }
        LyricsFont::Compact => {
            let text: String = giant.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" ");
            let spaced = text.chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ");
            rows.push(Line::from(Span::styled(truncate(&spaced, max_chars), active_style)));
        }
        LyricsFont::Normal => {
            let text: String = giant.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join("");
            rows.push(Line::from(Span::styled(truncate(&text, max_chars), active_style)));
        }
    }

    for text in context_below {
        rows.push(Line::from(Span::styled(
            truncate(&text, max_chars),
            dim_style,
        )));
    }
    f.render_widget(
        Paragraph::new(center_rows(rows, text_area.height))
            .alignment(Alignment::Center)
            .wrap(ratatui::widgets::Wrap { trim: false }),
        text_area,
    );

    // Cava-style spectrum bars standing on the status line.
    if viz_h > 0 {
        let viz_area = Rect {
            x: inner.x,
            y: text_area.y.saturating_add(text_area.height),
            width: inner.width,
            height: viz_h,
        };
        draw_spectrum_bars(f, app, viz_area);
    }

    // Status line: source / offset (left), keys / track title (right).
    let status_y = inner.y.saturating_add(inner.height.saturating_sub(status_h));
    let status_area = Rect { x: inner.x, y: status_y, width: inner.width, height: status_h };
    let left = if settings.show_source {
        format!(
            " {}  offset {:+}ms ",
            app.lyrics.as_ref().map(|l| l.source.as_str()).unwrap_or(""),
            offset_ms
        )
    } else {
        String::new()
    };
    let right = if settings.show_title {
        format!(" {} — {} ", track.name, track.artist())
    } else {
        " ? for keys ".into()
    };
    let half = status_area.width / 2;
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(&left, half as usize),
            dim_style,
        ))),
        Rect { x: status_area.x, y: status_y, width: half, height: 1 },
    );
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(
            truncate(&right, (status_area.width - half) as usize),
            dim_style,
        )))
        .alignment(Alignment::Right),
        Rect { x: status_area.x.saturating_add(half), y: status_y, width: status_area.width - half, height: 1 },
    );
}

/// Wrap styled text chunks to `max_chars` characters per block-font row.
fn wrap_block_chunks(chunks: &[(String, Style)], max_chars: usize) -> Vec<Vec<(String, Style)>> {
    let mut out = Vec::new();
    let mut cur: Vec<(String, Style)> = Vec::new();
    let mut used = 0usize;
    for (text, style) in chunks {
        for word in text.split_inclusive(' ') {
            let w = word.chars().count();
            if used > 0 && used + w > max_chars {
                out.push(std::mem::take(&mut cur));
                used = 0;
            }
            cur.push((word.to_string(), *style));
            used += w;
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Draw cava-style frequency bars from the live playback spectrum.
fn draw_spectrum_bars(f: &mut Frame, app: &App, area: Rect) {
    let colors = app.colors.clone();
    let bands = app.player.spectrum().snapshot();
    if bands.is_empty() || area.height == 0 || area.width == 0 {
        return;
    }
    let cols = bands.len();
    let col_w = (area.width as usize / cols).max(1);
    let bar_h = area.height as usize;
    let style = Style::default().fg(colors.dim);
    for row in 0..bar_h {
        let from_top = bar_h - 1 - row;
        let mut line = String::with_capacity(area.width as usize);
        for level in &bands {
            let height = (level.clamp(0.0, 1.0) * bar_h as f32).round() as usize;
            let filled = from_top >= bar_h.saturating_sub(height);
            for _ in 0..col_w {
                line.push(if filled { '█' } else { ' ' });
            }
        }
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(line, style))),
            Rect { x: area.x, y: area.y + row as u16, width: area.width, height: 1 },
        );
    }
}

fn draw_help(f: &mut Frame, app: &App) {
    let colors = app.colors.clone();
    let keys = &app.cfg.keys;
    // Display key names in a friendly form.
    let k = |s: &str| -> String {
        match crate::config::parse_key(s) {
            Some(code) => key_name(code),
            None => s.to_string(),
        }
    };
    let (key_quit, key_search, key_play, key_stop, key_next) = (k(&keys.quit), k(&keys.search), k(&keys.play_pause), k(&keys.stop), k(&keys.next));
    let (key_vu, key_vd, key_src, key_qual) = (k(&keys.volume_up), k(&keys.volume_down), k(&keys.cycle_source), k(&keys.cycle_quality));
    let (key_lyr, key_set, key_help, key_add) = (k(&keys.toggle_lyrics), k(&keys.settings), k(&keys.toggle_help), k(&keys.queue_add));
    let (key_tab, key_up, key_down, key_enter) = (k(&keys.tab), k(&keys.up), k(&keys.down), k(&keys.enter));
    let (key_v0, key_v1, key_v2, key_v3, key_v4, key_v5, key_discover) = (
        k(&keys.view_home), k(&keys.view_search), k(&keys.view_playlists),
        k(&keys.view_queue), k(&keys.view_artists), k(&keys.view_albums),
        k(&keys.view_discover),
    );
    let (key_radio, key_artist, key_album, key_like) = (
        k(&keys.song_radio), k(&keys.open_artist), k(&keys.open_album), k(&keys.toggle_like),
    );
    let (key_create, key_rename, key_delete, key_add_pl, key_remove, key_menu) = (
        k(&keys.create_playlist), k(&keys.rename_playlist), k(&keys.delete_playlist),
        k(&keys.add_to_playlist), k(&keys.remove_from_playlist), k(&keys.context_menu),
    );
    let area = centered_rect(72, 75, f.area());
    f.render_widget(Clear, area);
    let mut text = vec![
        Line::from(Span::styled(
            " rustify — keybindings ",
            Style::default()
                .fg(colors.on_accent)
                .bg(colors.accent)
                .add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from(format!("{:<14} focus Spotify search", key_search)),
        Line::from(format!("{:<14} play selected track / open selected playlist", key_enter)),
        Line::from(format!("{:<14} append selected track to queue", key_add)),
        Line::from(format!(
            "{}/{}/{}/{}/{}/{}/{}  home / for you / search / playlists / queue / artists / albums",
            key_v0, key_discover, key_v1, key_v2, key_v3, key_v4, key_v5
        )),
        Line::from(format!("{:<14} song radio for selected track", key_radio)),
        Line::from(format!("{:<14} artist / album of selected track", format!("{key_artist} / {key_album}"))),
        Line::from(format!("{:<14} like / unlike selected track", key_like)),
        Line::from(format!("{:<14} create / rename / delete playlist", format!("{key_create} / {key_rename} / {key_delete}"))),
        Line::from(format!("{:<14} add track to playlist / remove track", format!("{key_add_pl} / {key_remove}"))),
        Line::from(format!("{:<14} context menu for selected item", key_menu)),
        Line::from(format!("{:<14} switch pane focus", key_tab)),
        Line::from(format!("{:<14} move selection", format!("{key_up}/{key_down} or j/k"))),
        Line::from(format!("{:<14} pause / resume", key_play)),
        Line::from(format!("{:<14} next track / stop", format!("{key_next} / {key_stop}"))),
        Line::from(format!("{:<14} volume up / down", format!("{key_vu} / {key_vd}"))),
        Line::from(format!("{:<14} cycle audio source (auto/deezer/ytm/preview)", key_src)),
        Line::from(format!("{:<14} cycle audio quality (low/medium/high/best)", key_qual)),
        Line::from(format!("{:<14} toggle synced lyrics view", key_lyr)),
        Line::from(format!("{:<14} open settings", key_set)),
        Line::from(format!("{:<14} toggle this help", key_help)),
        Line::from(format!("{:<14} quit", key_quit)),
        Line::from(""),
        Line::from(Span::styled(" Mouse ", Style::default().fg(colors.accent))),
        Line::from("click row       play track / open playlist / mix"),
        Line::from("+ New playlist  create a Spotify playlist"),
        Line::from("scroll wheel    move selection"),
        Line::from("click search    type a query"),
        Line::from("click transport prev / play / next"),
        Line::from("click [L][Q][S][?] lyrics / queue / settings / help"),
        Line::from("click/drag bar  seek"),
        Line::from(""),
        Line::from(Span::styled(
            "Press ?, Esc, or click to close",
            Style::default().fg(colors.dim),
        )),
    ];
    text.truncate(area.height.saturating_sub(2) as usize);
    f.render_widget(
        Paragraph::new(text).block(Block::default().borders(Borders::ALL).title(" Help ")),
        area,
    );
}

/// Build fixed-width transport buttons and their exact clickable rects.
/// Each button is 6 cells wide regardless of whether the probed icon occupies
/// 1 or 2 cells, so rendered positions and hit regions never drift.
fn transport_buttons(
    center: Rect,
    prev: &str,
    toggle: &str,
    next: &str,
    accent: Color,
    on_accent: Color,
    muted: Color,
) -> ([Rect; 3], Line<'static>) {
    let btn_w = 6u16;
    let gap = 2u16;
    let total_w = btn_w * 3 + gap * 2;
    let start_x = center.x.saturating_add(center.width.saturating_sub(total_w) / 2);
    let y = center.y;
    let rects = [
        Rect { x: start_x, y, width: btn_w, height: 1 },
        Rect { x: start_x.saturating_add(btn_w + gap), y, width: btn_w, height: 1 },
        Rect { x: start_x.saturating_add((btn_w + gap) * 2), y, width: btn_w, height: 1 },
    ];
    let pad = start_x.saturating_sub(center.x) as usize;
    let mut spans = vec![Span::raw(" ".repeat(pad))];
    for (i, icon) in [prev, toggle, next].into_iter().enumerate() {
        let icon_pad = " ".repeat(2usize.saturating_sub(Span::raw(icon).width()));
        let style = if i == 1 {
            Style::default().fg(on_accent).bg(accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(muted)
        };
        spans.push(Span::styled(format!("[ {icon}{icon_pad} ]"), style));
        spans.push(Span::raw("  "));
    }
    (rects, Line::from(spans))
}

fn draw_overlay(f: &mut Frame, app: &App, overlay: &Overlay) {
    let colors = app.colors.clone();
    let area = centered_rect(50, 50, app.rects.screen);
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(colors.accent));
    let inner = block.inner(area);
    f.render_widget(block, area);

    match overlay {
        Overlay::Text { kind, value } => {
            let title = match kind {
                TextPrompt::CreatePlaylist => " New playlist name ",
                TextPrompt::RenamePlaylist => " Rename playlist ",
            };
            f.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(value, Style::default().fg(colors.fg)),
                    Span::styled("█", Style::default().fg(colors.info)),
                ]))
                .block(Block::default().title(title).borders(Borders::NONE)),
                inner,
            );
            let hint = Rect { x: inner.x, y: inner.y.saturating_add(2), width: inner.width, height: 1 };
            f.render_widget(
                Paragraph::new(" Enter to save · Esc to cancel ").style(Style::default().fg(colors.dim)),
                hint,
            );
        }
        Overlay::Picker { selected } => {
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    " Add track to playlist ",
                    Style::default().fg(colors.accent),
                ))),
                inner,
            );
            let rows = list_body(inner);
            let items: Vec<ListItem> = app
                .playlists
                .iter()
                .map(|(name, _)| ListItem::new(Line::from(Span::styled(name.clone(), Style::default().fg(colors.fg)))))
                .collect();
            let mut state = ListState::default();
            state.select(Some((*selected).min(app.playlists.len().saturating_sub(1))));
            let list = List::new(items)
                .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
                .highlight_symbol("> ");
            f.render_stateful_widget(list, rows, &mut state);
        }
        Overlay::Menu { selected, items, target } => {
            let title = format!(" Actions — {} ", truncate(&target.title(), 40));
            f.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    title,
                    Style::default().fg(colors.accent),
                ))),
                inner,
            );
            let rows = list_body(inner);
            let list_items: Vec<ListItem> = items
                .iter()
                .map(|a| ListItem::new(Line::from(Span::styled(a.label(), Style::default().fg(colors.fg)))))
                .collect();
            let mut state = ListState::default();
            state.select(Some((*selected).min(items.len().saturating_sub(1))));
            let list = List::new(list_items)
                .highlight_style(Style::default().bg(colors.bar_bg).add_modifier(Modifier::BOLD))
                .highlight_symbol("> ");
            f.render_stateful_widget(list, rows, &mut state);
        }
        Overlay::Confirm { action } => {
            let ConfirmAction::DeletePlaylist { name, .. } = action;
            let msg = format!("Delete playlist “{name}”?");
            f.render_widget(
                Paragraph::new(vec![
                    Line::from(Span::styled(msg, Style::default().fg(colors.fg))),
                    Line::from(""),
                    Line::from(Span::styled(" [y] Confirm ", Style::default().fg(colors.info))),
                    Line::from(Span::styled(" [n/Esc] Cancel ", Style::default().fg(colors.dim))),
                ]),
                inner,
            );
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let popup_layout = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(popup_layout[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: u16, y: u16, w: u16, h: u16) -> Rect {
        Rect { x, y, width: w, height: h }
    }

    #[test]
    fn click_maps_row_to_list_index_with_scroll_offset() {
        let area = rect(5, 10, 30, 5);
        assert_eq!(list_index_at(area, 0, 10, 100), Some(0));
        assert_eq!(list_index_at(area, 0, 13, 100), Some(3));
        assert_eq!(list_index_at(area, 7, 13, 100), Some(10));
        assert_eq!(list_index_at(area, 0, 13, 2), Some(1));
        assert_eq!(list_index_at(area, 0, 13, 0), None);
        assert_eq!(list_index_at(area, 0, 9, 100), None);
    }

    #[test]
    fn gauge_click_maps_to_seek_ratio() {
        let g = rect(10, 20, 50, 1);
        assert!((seek_ratio(g, 10) - 0.0).abs() < 1e-9);
        assert!((seek_ratio(g, 35) - 25.0 / 49.0).abs() < 1e-9);
        assert!((seek_ratio(g, 59) - 1.0).abs() < 1e-9);
        assert!((seek_ratio(g, 5) - 0.0).abs() < 1e-9);
        assert!((seek_ratio(g, 80) - 0.0).abs() < 1e-9);
        // 10-cell volume slider: rightmost cell reaches 100%.
        let vol = rect(40, 10, 10, 1);
        assert!((seek_ratio(vol, 49) - 1.0).abs() < 1e-9);
        assert!((seek_ratio(vol, 40) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn rect_contains_checks_bounds() {
        let r = rect(2, 3, 4, 5);
        let lr = LayoutRects { main_rows: r, ..Default::default() };
        assert!(lr.contains(r, 2, 3));
        assert!(lr.contains(r, 5, 7));
        assert!(!lr.contains(r, 6, 7));
        assert!(!lr.contains(r, 5, 8));
        assert!(!lr.contains(r, 1, 3));
    }

    #[test]
    fn titled_borderless_block_consumes_a_row() {
        // This is why list views render titles as separate lines and keep
        // `main_rows` aligned with the list's actual first item.
        let area = rect(0, 0, 20, 5);
        let inner = Block::default()
            .title(" Queue ")
            .borders(Borders::NONE)
            .inner(area);
        assert_eq!(inner.y, area.y + 1);
        assert_eq!(inner.height, area.height - 1);
    }

    #[test]
    fn transport_buttons_align_with_hit_rects() {
        for icons in [("⏮", "⏸", "⏭"), ("|<", "||", ">|"), ("▶", "||", "⏭")] {
            let center = rect(10, 0, 48, 1);
            let (rects, line) = transport_buttons(
                center,
                icons.0,
                icons.1,
                icons.2,
                Color::Green,
                Color::Black,
                Color::Gray,
            );
            let mut x = center.x as usize + line.spans[0].width();
            for (i, r) in rects.iter().enumerate() {
                let span = &line.spans[1 + i * 2];
                assert_eq!(span.width(), r.width as usize, "button {i} width");
                assert_eq!(x, r.x as usize, "button {i} x position");
                x += span.width() + 2;
            }
            let total: usize = line.spans.iter().map(|s| s.width()).sum();
            assert!(total <= center.width as usize);
        }
    }

    #[test]
    fn center_rows_pads_above_and_below() {
        let rows = vec![Line::raw("a"), Line::raw("b")];
        let out = center_rows(rows, 10);
        assert_eq!(out.len(), 10);
        assert_eq!(out[4].spans[0].content, "a");
        assert_eq!(out[5].spans[0].content, "b");
        let tall = center_rows(vec![Line::raw("x")], 2);
        assert_eq!(tall.len(), 2);
        assert_eq!(tall[0].spans[0].content, "x");
    }

    #[test]
    fn wrap_block_chunks_splits_long_lines() {
        let chunks = vec![
            ("hello ".into(), Style::default()),
            ("world ".into(), Style::default()),
            ("again".into(), Style::default()),
        ];
        let rows = wrap_block_chunks(&chunks, 12);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].iter().map(|(t, _)| t.as_str()).collect::<String>(), "hello world ");
        assert_eq!(rows[1].iter().map(|(t, _)| t.as_str()).collect::<String>(), "again");
    }

    #[test]
    fn cleared_hit_rect_does_not_capture_clicks() {
        // When leaving Home, `home_grid` is cleared so song-list clicks
        // are not swallowed by the card-grid branch.
        let lr = LayoutRects::default();
        assert!(!lr.contains(lr.home_grid, 10, 10));
    }

    #[test]
    fn home_grid_maps_cells_to_playlist_indices() {
        let area = rect(0, 0, 60, 9);
        assert_eq!(grid_index_at(area, 2, 1, 8, 3, 3), Some(0));
        assert_eq!(grid_index_at(area, 22, 1, 8, 3, 3), Some(1));
        assert_eq!(grid_index_at(area, 42, 1, 8, 3, 3), Some(2));
        assert_eq!(grid_index_at(area, 2, 4, 8, 3, 3), Some(3));
        assert_eq!(grid_index_at(area, 2, 7, 8, 3, 3), Some(6));
        assert_eq!(grid_index_at(area, 2, 7, 5, 3, 3), None);
        assert_eq!(grid_index_at(area, 61, 1, 8, 3, 3), None);
    }

}
