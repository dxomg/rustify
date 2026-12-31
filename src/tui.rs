use std::{
    io,
    time::{Duration, Instant},
};

use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event as CEvent, KeyCode, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen,
    },
};
use ratatui::{
    backend::CrosstermBackend,
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph},
    Frame, Terminal,
};
use tokio::sync::mpsc;

use crate::{
    block_font,
    config::{
        key_name, Action, Config, LineStyle, LyricsFont, Source,
    },
    lyrics::{fetch as fetch_lyrics, Lyrics},
    player::AudioPlayer,
    settings_ui::{self, SettingsState, TextField},
    sources::{self, AudioSource},
    spotify::{Spotify, TrackInfo},
    theme::ThemeColors,
};

type TuiResult = Result<(), Box<dyn std::error::Error>>;

enum Msg {
    Key(CEvent),
    Tick,
    Tracks(Vec<TrackInfo>),
    Playlists(Vec<(String, String)>),
    PlaylistTracks(String, Vec<TrackInfo>),
    Audio(AudioSource, TrackInfo),
    Lyrics(Option<Lyrics>),
    Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Search,
    Playlists,
    PlaylistTracks,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    List,
    Queue,
}

/// Screen regions recorded during rendering, used to map mouse coordinates.
#[derive(Clone, Copy, Default)]
struct LayoutRects {
    list: Rect,
    queue: Rect,
    search: Rect,
    now_playing: Rect,
    gauge: Rect,
}

impl LayoutRects {
    fn contains(&self, r: Rect, col: u16, row: u16) -> bool {
        col >= r.x && col < r.x.saturating_add(r.width) && row >= r.y && row < r.y.saturating_add(r.height)
    }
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
    ((col.saturating_sub(x)) as f64 / gauge.width.max(1) as f64).clamp(0.0, 1.0)
}

struct App {
    cfg: Config,
    colors: ThemeColors,
    spotify: Spotify,
    http: reqwest::Client,
    player: AudioPlayer,
    view: View,
    playlist_name: String,
    pane: Pane,
    input: String,
    editing: bool,
    tracks: Vec<TrackInfo>,
    playlists: Vec<(String, String)>,
    list_state: ListState,
    queue_state: ListState,
    queue: Vec<TrackInfo>,
    queue_index: Option<usize>,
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
    lyrics: Option<Lyrics>,
    rects: LayoutRects,
    last_click: Option<(Instant, u16, u16)>,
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

    let mut list_state = ListState::default();
    list_state.select(Some(0));
    let colors = cfg.theme.resolved();
    let volume = cfg.volume;
    let mut app = App {
        player: AudioPlayer::new(volume),
        cfg,
        colors,
        spotify,
        http,
        view: View::Playlists,
        playlist_name: String::new(),
        pane: Pane::List,
        input: String::new(),
        editing: false,
        tracks: Vec::new(),
        playlists: Vec::new(),
        list_state,
        queue_state: ListState::default(),
        queue: Vec::new(),
        queue_index: None,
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
        lyrics: None,
        rects: LayoutRects::default(),
        last_click: None,
    };
    app.load_playlists(tx.clone());
    let warm_cfg = app.cfg.clone();
    tokio::spawn(async move {
        if let Err(err) = sources::ytdlp_binary(&warm_cfg).await {
            log::warn!("yt-dlp auto-setup failed: {err}");
        }
    });

    while let Some(msg) = rx.recv().await {
        app.handle(msg, &tx);
        if app.should_quit {
            break;
        }
        terminal.draw(|f| draw(f, &mut app))?;
    }
    app.player.stop();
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
                .search(&query)
                .await
                .map(Msg::Tracks)
                .map_err(|e| format!("search: {e}"))
        });
    }

    fn open_playlist(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let Some((name, uri)) = self.playlists.get(self.selected()).cloned() else {
            return;
        };
        self.view = View::PlaylistTracks;
        self.playlist_name = name.clone();
        self.status = format!("Loading playlist “{name}”…");
        let spotify = self.spotify.clone();
        self.spawn(tx, move || async move {
            spotify
                .playlist_tracks(&uri)
                .await
                .map(|tracks| Msg::PlaylistTracks(name, tracks))
                .map_err(|e| format!("playlist: {e}"))
        });
    }

    fn play_current(&mut self, tx: mpsc::UnboundedSender<Msg>) {
        let Some(idx) = self.queue_index else {
            return;
        };
        let Some(track) = self.queue.get(idx).cloned() else {
            return;
        };
        self.status = format!("Resolving audio for {}…", track.name);
        self.resolving = true;
        self.now_playing = Some(track.clone());
        self.audio_label = "resolving…".to_string();
        self.lyrics = None;
        self.player.stop();
        let http = self.http.clone();
        let cfg = self.cfg.clone();
        let lyric_http = self.http.clone();
        let lyric_track = track.clone();
        let lyric_cfg = self.cfg.clone();
        let lyric_tx = tx.clone();
        tokio::spawn(async move {
            let lyrics = fetch_lyrics(&lyric_http, &lyric_track, &lyric_cfg.lyrics).await;
            let _ = lyric_tx.send(Msg::Lyrics(lyrics));
        });
        tokio::spawn(async move {
            match sources::resolve(&http, &track, cfg.source, &cfg).await {
                Ok(audio) => {
                    let _ = tx.send(Msg::Audio(audio, track));
                }
                Err(err) => {
                    let _ = tx.send(Msg::Error(err.to_string()));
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
                self.player.stop();
                self.resolving = false;
                self.now_playing = None;
                self.queue_index = None;
                self.status = "End of queue".to_string();
            }
        }
    }

    fn stop_playback(&mut self) {
        self.player.stop();
        self.resolving = false;
        self.now_playing = None;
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
            Pane::List => (
                match self.view {
                    View::Playlists => self.playlists.len(),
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
                View::Playlists => self.open_playlist(tx),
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
        }
    }

    fn is_double_click(&mut self, col: u16, row: u16) -> bool {
        let now = Instant::now();
        if let Some((t, c, r)) = self.last_click {
            if now.duration_since(t) < Duration::from_millis(450) && c == col && r == row {
                self.last_click = None;
                return true;
            }
        }
        self.last_click = Some((now, col, row));
        false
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
            if let MouseEventKind::ScrollUp | MouseEventKind::ScrollDown = me.kind {
                let delta = if me.kind == MouseEventKind::ScrollUp { -1 } else { 1 };
                self.settings_move(delta);
            }
            return;
        }
        let (col, row) = (me.column, me.row);
        let in_list = self.rects.contains(self.rects.list, col, row);
        let in_queue = self.rects.contains(self.rects.queue, col, row);
        let in_search = self.rects.contains(self.rects.search, col, row);
        let in_np = self.rects.contains(self.rects.now_playing, col, row);
        let in_gauge = self.rects.contains(self.rects.gauge, col, row);

        match me.kind {
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let delta = if me.kind == MouseEventKind::ScrollUp {
                    -1
                } else {
                    1
                };
                if in_queue {
                    self.pane = Pane::Queue;
                } else if in_list || !in_search && !in_np && !in_gauge {
                    self.pane = Pane::List;
                }
                self.move_selection(delta);
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if in_search {
                    self.editing = true;
                    self.pane = Pane::List;
                    return;
                }
                if in_gauge {
                    self.seek_to_column(col);
                    return;
                }
                if in_np {
                    self.toggle_pause();
                    return;
                }
                if in_list {
                    self.pane = Pane::List;
                    let len = match self.view {
                        View::Playlists => self.playlists.len(),
                        _ => self.tracks.len(),
                    };
                    if let Some(idx) =
                        list_index_at(self.rects.list, self.list_state.offset(), row, len)
                    {
                        self.list_state.select(Some(idx));
                        if self.is_double_click(col, row) {
                            self.activate(tx);
                        }
                    }
                } else if in_queue {
                    self.pane = Pane::Queue;
                    if let Some(idx) = list_index_at(
                        self.rects.queue,
                        self.queue_state.offset(),
                        row,
                        self.queue.len(),
                    ) {
                        self.queue_state.select(Some(idx));
                        if self.is_double_click(col, row) {
                            self.activate(tx);
                        }
                    }
                }
            }
            MouseEventKind::Drag(MouseButton::Left) if in_gauge => {
                self.seek_to_column(col);
            }
            _ => {}
        }
    }

    fn seek_to_column(&mut self, col: u16) {
        let Some(track) = &self.now_playing else {
            return;
        };
        let ratio = seek_ratio(self.rects.gauge, col);
        let target = Duration::from_millis((ratio * track.duration_ms.max(0) as f64) as u64);
        self.player.seek(target);
        self.status = format!("Seeked to {:02}:{:02}", target.as_secs() / 60, target.as_secs() % 60);
    }

    fn handle(&mut self, msg: Msg, tx: &mpsc::UnboundedSender<Msg>) {
        if matches!(msg, Msg::Key(_) | Msg::Tracks(_) | Msg::Playlists(_) | Msg::PlaylistTracks(_, _) | Msg::Audio(_, _) | Msg::Lyrics(_)) {
            self.status_error = false;
        }
        match msg {
            Msg::Key(CEvent::Key(key)) if key.kind != KeyEventKind::Press => {}
            Msg::Key(CEvent::Key(key)) => self.handle_key(key, tx.clone()),
            Msg::Key(CEvent::Mouse(me)) => self.handle_mouse(me, tx.clone()),
            Msg::Key(_) => {}
            Msg::Tick => {
                if let Some(err) = self.player.last_error() {
                    self.status = format!("playback error: {err}");
                    self.status_error = true;
                    self.now_playing = None;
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
                self.tracks = tracks;
                self.list_state.select(Some(0));
                self.pane = Pane::List;
                self.status = format!("{} Spotify track(s)", self.tracks.len());
            }
            Msg::Playlists(playlists) => {
                self.loading = false;
                self.playlists = playlists;
                self.list_state.select(Some(0));
                self.status = format!("{} playlist(s) — {} to search", self.playlists.len(), self.cfg.keys.search);
            }
            Msg::PlaylistTracks(name, tracks) => {
                self.loading = false;
                self.playlist_name = name.clone();
                self.tracks = tracks;
                self.list_state.select(Some(0));
                self.pane = Pane::List;
                self.status = format!("{} track(s) in “{name}”", self.tracks.len());
            }
            Msg::Audio(audio, track) => {
                self.resolving = false;
                self.audio_label = audio.label.clone();
                self.status = format!("Playing {} — {} ({:?})", track.name, audio.label, audio.via);
                self.player.play(audio);
            }
            Msg::Lyrics(lyrics) => {
                self.lyrics = lyrics;
            }
            Msg::Error(err) => {
                self.loading = false;
                self.resolving = false;
                self.now_playing = None;
                self.status = err;
                self.status_error = true;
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

    fn settings_step(&mut self, dir: i32) {
        if self.settings.tab == settings_ui::SettingsTab::Keys {
            if let Some(action) = Action::ALL.get(self.settings.selected).copied() {
                self.settings.rebind = Some(action);
            }
            return;
        }
        self.settings_change(dir);
    }

    fn settings_change(&mut self, dir: i32) {
        let tab = self.settings.tab;
        let idx = self.settings.selected;
        let prev_mouse = self.cfg.ui.mouse;
        let prev_volume = self.cfg.volume;
        // Text fields are only opened with Enter; cycling them is a no-op.
        let _ = settings_ui::cycle(&mut self.cfg, tab, idx, dir);
        if self.cfg.ui.mouse != prev_mouse {
            self.toggle_mouse_capture(self.cfg.ui.mouse);
        }
        if (self.cfg.volume - prev_volume).abs() > f32::EPSILON {
            self.player.set_volume(self.cfg.volume);
        }
        self.reload_theme();
        self.save_cfg();
    }

    fn settings_enter(&mut self) {
        let tab = self.settings.tab;
        let idx = self.settings.selected;
        match tab {
            settings_ui::SettingsTab::Keys => {
                if let Some(action) = Action::ALL.get(idx).copied() {
                    self.settings.rebind = Some(action);
                }
            }
            settings_ui::SettingsTab::Ui if idx == 1 => {
                self.settings_change(1);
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
            settings_ui::SettingsTab::Audio if idx == 4 || idx == 5 => {
                let field = if idx == 4 { TextField::DzmediaUrl } else { TextField::YtdlpFormat };
                self.settings.text_edit = Some((field, field.get(&self.cfg)));
            }
            _ => {
                self.settings_change(1);
            }
        }
    }

    fn handle_settings_key(&mut self, key: crossterm::event::KeyEvent) {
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
                self.settings_step(1)
            }
            KeyCode::Left | KeyCode::Char('h') | KeyCode::Char('-') => self.settings_step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.settings_move(1),
            KeyCode::Up | KeyCode::Char('k') => self.settings_move(-1),
            KeyCode::Enter => self.settings_enter(),
            _ => {}
        }
    }

    fn handle_key(&mut self, key: crossterm::event::KeyEvent, tx: mpsc::UnboundedSender<Msg>) {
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
            self.handle_settings_key(key);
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
                _ => {
                    if key.code == KeyCode::Esc {
                        self.show_lyrics = false;
                    }
                }
            }
            return;
        }

        match action {
            Some(Action::Quit) => self.should_quit = true,
            Some(Action::ToggleHelp) => self.show_help = true,
            Some(Action::Search) => self.editing = true,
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
                self.pane = match self.pane {
                    Pane::List => Pane::Queue,
                    Pane::Queue => Pane::List,
                };
            }
            Some(Action::Down) => self.move_selection(1),
            Some(Action::Up) => self.move_selection(-1),
            Some(Action::Enter) => self.activate(tx),
            Some(Action::QueueAdd) => {
                if self.pane == Pane::List && self.view != View::Playlists {
                    if let Some(track) = self.tracks.get(self.selected()).cloned() {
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
                self.status = format!("Source: {}", self.cfg.source);
            }
            Some(Action::CycleQuality) => {
                self.cfg.audio_quality = self.cfg.audio_quality.next();
                self.save_cfg();
                self.status = format!("Audio quality: {}", self.cfg.audio_quality);
            }
            Some(Action::ToggleLyrics) => {
                self.show_lyrics = !self.show_lyrics;
            }
            Some(Action::Settings) => {
                self.show_settings = true;
            }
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
    let colors = app.colors.clone();
    let show_status = app.cfg.ui.show_status_bar;
    let show_hint = app.cfg.ui.show_help_hint;

    let mut constraints = vec![Constraint::Length(1), Constraint::Min(4), Constraint::Length(3), Constraint::Length(4)];
    if show_status || show_hint {
        constraints.push(Constraint::Length(1));
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(f.area());

    // Header
    let header = Line::from(vec![
        Span::styled(
            " rustify ",
            Style::default()
                .fg(colors.on_accent)
                .bg(colors.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  Spotify metadata ▸ Deezer / YouTube Music", Style::default().fg(colors.fg)),
        Span::styled(
            format!(
                "   [source: {} | quality: {}]",
                app.cfg.source, app.cfg.audio_quality
            ),
            Style::default().fg(colors.info),
        ),
    ]);
    f.render_widget(Paragraph::new(header), chunks[0]);

    // Main panes
    let split = app.cfg.ui.layout_split.clamp(20, 80);
    let panes = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(split), Constraint::Percentage(100 - split)])
        .split(chunks[1]);
    app.rects.list = Block::default().borders(Borders::ALL).inner(panes[0]);
    app.rects.queue = Block::default().borders(Borders::ALL).inner(panes[1]);
    app.rects.search = Block::default().borders(Borders::ALL).inner(chunks[2]);
    draw_list(f, app, panes[0]);
    draw_queue(f, app, panes[1]);

    // Search input
    let input_style = if app.editing {
        Style::default().fg(colors.info).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(colors.dim)
    };
    let search_key = app.cfg.keys.search.clone();
    let title = if app.editing {
        " Search Spotify (Enter to search, Esc to cancel) "
    } else {
        " Search "
    };
    let search = Paragraph::new(Line::from(vec![
        Span::styled("❯ ", input_style),
        Span::styled(&app.input, Style::default().fg(colors.fg)),
        if app.editing {
            Span::styled("█", Style::default().fg(colors.info))
        } else {
            Span::raw("")
        },
        if app.editing {
            Span::raw("")
        } else {
            Span::styled(format!("   press {search_key} to type"), Style::default().fg(colors.dim))
        },
    ]))
    .block(Block::default().borders(Borders::ALL).title(title));
    f.render_widget(search, chunks[2]);

    // Now playing
    draw_now_playing(f, app, chunks[3]);

    // Status / hints
    if show_status || show_hint {
        let hints = if app.loading {
            "Loading…".to_string()
        } else {
            app.status.clone()
        };
        let text = if show_hint {
            format!(" {}   |   {} settings   {} lyrics   {} help", hints, app.cfg.keys.settings, app.cfg.keys.toggle_lyrics, app.cfg.keys.toggle_help)
        } else {
            format!(" {hints}")
        };
        let status_color = if app.status_error { colors.error } else { colors.info };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(text, Style::default().fg(status_color)))),
            chunks[4],
        );
    }

    if app.show_settings {
        settings_ui::draw(f, &app.cfg, &app.settings, &colors);
    } else if app.show_lyrics {
        draw_lyrics(f, app);
    } else if app.show_help {
        draw_help(f, app);
    }
}

/// Key name stored in the config when rebinding an action. Single characters
/// keep their case (so `s` and `S` remain distinct), named keys are lowercase.
fn rebind_name(code: KeyCode) -> String {
    match code {
        KeyCode::Char(c) => c.to_string(),
        other => key_name(other).to_ascii_lowercase(),
    }
}

fn aligned_slice(text: &str, width: usize) -> Vec<char> {
    // Keep the tail of the line so the newest sung words stay visible.
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width || width == 0 {
        chars
    } else {
        chars[chars.len() - width..].to_vec()
    }
}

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
    let raw_pos = app.player.position().as_millis() as u64;
    let pos_ms = (raw_pos as i64 + settings.offset_ms).max(0) as u64;
    let title = format!(" Lyrics — {} — {} ", track.name, track.artists.join(", "));
    let block = Block::default().borders(Borders::ALL).title(title);
    let inner = block.inner(area);
    f.render_widget(block, area);

    let width = inner.width.max(1) as usize;
    let mut rows: Vec<Line> = Vec::new();

    let active_style = Style::default().fg(colors.highlight).add_modifier(Modifier::BOLD);
    let sung_style = Style::default().fg(colors.highlight);
    let past_style = Style::default().fg(colors.dim);
    let future_style = Style::default().fg(colors.muted);

    match &app.lyrics {
        None => rows.push(Line::from(Span::styled(
            if settings.enabled { "Loading lyrics…" } else { "Lyrics disabled" },
            Style::default().fg(if settings.enabled { colors.dim } else { colors.error }),
        ))),
        Some(lyrics) if lyrics.lines.is_empty() => rows.push(Line::from(Span::styled(
            "No lyrics found for this track",
            Style::default().fg(colors.error),
        ))),
        Some(lyrics) => {
            let active = lyrics.active_index(pos_ms).unwrap_or(0);
            let active_word = lyrics.active_word(active, pos_ms);
            let total = lyrics.lines.len();

            // Window of lines depending on font size.
            let line_rows: usize = match settings.font {
                LyricsFont::Normal => 1,
                LyricsFont::Compact => 2,
                LyricsFont::Block => 4,
            };
            let visible = (inner.height.max(1) as usize / line_rows).max(1);
            let ctx = (settings.context_lines as usize).min(visible / 2);
            let start = active.saturating_sub(ctx);
            let end = (active + ctx + 1).min(total);

            // Block font: show one line at a time (the active one).
            if settings.font == LyricsFont::Block {
                let line = &lyrics.lines[active];
                let text = settings.case.apply(&line.text);
                let rows_needed = block_font::render(&text, active_style);
                for r in rows_needed {
                    rows.push(r);
                }
            } else {
                for idx in start..end {
                    if settings.font == LyricsFont::Compact && idx > start {
                        rows.push(Line::raw(""));
                    }
                    let line = &lyrics.lines[idx];
                    let rendered = if settings.font == LyricsFont::Compact {
                        settings.case.apply(&line.text).chars().map(|c| c.to_string()).collect::<Vec<_>>().join(" ")
                    } else {
                        settings.case.apply(&line.text)
                    };
                    let is_active = idx == active;
                    let base = if is_active {
                        active_style
                    } else if idx < active {
                        past_style
                    } else {
                        future_style
                    };

                    if !is_active || settings.line_style == LineStyle::Plain {
                        let style = if is_active { active_style } else { base };
                        rows.push(Line::from(Span::styled(rendered, style)));
                        continue;
                    }

                    if settings.whole_lines {
                        rows.push(Line::from(Span::styled(rendered, active_style)));
                        continue;
                    }

                    match settings.line_style {
                        LineStyle::Highlight => {
                            if line.words.is_empty() {
                                rows.push(Line::from(Span::styled(rendered, active_style)));
                            } else {
                                let mut spans = Vec::new();
                                for (wi, word) in line.words.iter().enumerate() {
                                    let text = settings.case.apply(&word.text);
                                    let ws = if Some(wi) == active_word {
                                        Style::default()
                                            .fg(colors.info)
                                            .add_modifier(Modifier::BOLD)
                                    } else if active_word.is_some_and(|aw| wi < aw) {
                                        sung_style
                                    } else {
                                        Style::default().fg(colors.fg)
                                    };
                                    spans.push(Span::styled(text, ws));
                                }
                                rows.push(Line::from(spans));
                            }
                        }
                        LineStyle::Reveal => {
                            // Show only the words sung so far (plus the current one)
                            // when word timing exists, otherwise whole line.
                            if line.words.is_empty() {
                                rows.push(Line::from(Span::styled(rendered, active_style)));
                            } else {
                                let upto = active_word.map(|w| w + 1).unwrap_or(line.words.len());
                                let mut spans = Vec::new();
                                for (wi, word) in line.words.iter().enumerate().take(upto) {
                                    let text = settings.case.apply(&word.text);
                                    let ws = if Some(wi) == active_word {
                                        Style::default()
                                            .fg(colors.info)
                                            .add_modifier(Modifier::BOLD)
                                    } else {
                                        sung_style
                                    };
                                    spans.push(Span::styled(text, ws));
                                }
                                rows.push(Line::from(spans));
                            }
                        }
                        LineStyle::Brighten => {
                            let progress = if let (Some(aw), false) = (active_word, line.words.is_empty()) {
                                Some(aw)
                            } else {
                                None
                            };
                            if line.words.is_empty() || progress.is_none() {
                                // Fall back to a horizontal progress wipe.
                                let chars = aligned_slice(&rendered, width);
                                let elapsed = line.end_ms.map(|e| {
                                    let span = e.saturating_sub(line.start_ms).max(1);
                                    pos_ms.saturating_sub(line.start_ms).min(span) as f64 / span as f64
                                }).unwrap_or(0.0);
                                let split = (chars.len() as f64 * elapsed) as usize;
                                let bright: String = chars[..split.min(chars.len())].iter().collect();
                                let dim: String = chars[split.min(chars.len())..].iter().collect();
                                rows.push(Line::from(vec![
                                    Span::styled(bright, active_style),
                                    Span::styled(dim, future_style),
                                ]));
                            } else {
                                let aw = progress.unwrap();
                                let mut spans = Vec::new();
                                for (wi, word) in line.words.iter().enumerate() {
                                    let text = settings.case.apply(&word.text);
                                    let ws = if wi <= aw { active_style } else { future_style };
                                    spans.push(Span::styled(text, ws));
                                }
                                rows.push(Line::from(spans));
                            }
                        }
                        LineStyle::Plain => {
                            rows.push(Line::from(Span::styled(rendered, base)));
                        }
                    }
                }
            }
        }
    }

    let para = Paragraph::new(rows)
        .alignment(Alignment::Center)
        .wrap(ratatui::widgets::Wrap { trim: false });
    f.render_widget(para, inner);

    if settings.show_source {
        let source = app.lyrics.as_ref().map(|l| l.source.as_str()).unwrap_or("");
        let footer = Rect {
            x: inner.x,
            y: inner.y + inner.height.saturating_sub(1),
            width: inner.width,
            height: 1,
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {source}  offset {:+}ms  Esc: close ", settings.offset_ms),
                Style::default().fg(colors.dim),
            ))),
            footer,
        );
    }
}

fn draw_list(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let (title, items): (String, Vec<ListItem>) = match app.view {
        View::Playlists => (
            format!(" Playlists ({}) ", app.playlists.len()),
            app.playlists
                .iter()
                .enumerate()
                .map(|(i, (name, uri))| {
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("{:>3}. ", i + 1), Style::default().fg(colors.dim)),
                        Span::styled(name.clone(), Style::default().fg(colors.fg)),
                        Span::styled(format!("   {uri}"), Style::default().fg(colors.dim)),
                    ]))
                })
                .collect(),
        ),
        View::Search | View::PlaylistTracks => {
            let title = if app.view == View::Search {
                format!(" Spotify search ({}) ", app.tracks.len())
            } else {
                format!(" {} ({}) ", app.playlist_name, app.tracks.len())
            };
            (
                title,
                app.tracks
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        ListItem::new(Line::from(vec![
                            Span::styled(
                                format!("{:>3}. ", i + 1),
                                Style::default().fg(colors.dim),
                            ),
                            Span::styled(t.name.clone(), Style::default().fg(colors.fg)),
                            Span::styled(
                                format!(" — {}", t.artist()),
                                Style::default().fg(colors.muted),
                            ),
                            Span::styled(
                                format!("  [{}]", t.album),
                                Style::default().fg(colors.dim),
                            ),
                        ]))
                    })
                    .collect(),
            )
        }
    };

    let focused = app.pane == Pane::List;
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(if focused {
                    Style::default().fg(colors.accent)
                } else {
                    Style::default().fg(colors.dim)
                }),
        )
        .highlight_style(
            Style::default()
                .bg(colors.bar_bg)
                .fg(colors.fg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    f.render_stateful_widget(list, area, &mut app.list_state);
}

fn draw_queue(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let items: Vec<ListItem> = app
        .queue
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let marker = if app.queue_index == Some(i) {
                "▶ "
            } else {
                "  "
            };
            ListItem::new(Line::from(vec![
                Span::styled(marker, Style::default().fg(colors.accent)),
                Span::styled(t.name.clone(), Style::default().fg(colors.fg)),
                Span::styled(
                    format!(" — {}", t.artist()),
                    Style::default().fg(colors.muted),
                ),
            ]))
        })
        .collect();
    let focused = app.pane == Pane::Queue;
    let list = List::new(items)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Queue ({}) ", app.queue.len()))
                .border_style(if focused {
                    Style::default().fg(colors.accent)
                } else {
                    Style::default().fg(colors.dim)
                }),
        )
        .highlight_style(
            Style::default()
                .bg(colors.bar_bg)
                .fg(colors.fg)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▸ ");
    f.render_stateful_widget(list, area, &mut app.queue_state);
}

fn draw_now_playing(f: &mut Frame, app: &mut App, area: Rect) {
    let colors = app.colors.clone();
    let (line, ratio, label) = match &app.now_playing {
        Some(track) => {
            let pos = app.player.position();
            let total = track.duration_ms.max(1) as u64;
            let ratio = (pos.as_millis() as f64 / total as f64).clamp(0.0, 1.0);
            let state = if app.player.is_done() {
                "…"
            } else if app.player.is_paused() {
                "⏸"
            } else {
                "▶"
            };
            (
                Line::from(vec![
                    Span::styled(format!(" {state} "), Style::default().fg(colors.accent)),
                    Span::styled(
                        track.name.clone(),
                        Style::default().fg(colors.fg).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        format!(" — {}", track.artist()),
                        Style::default().fg(colors.muted),
                    ),
                    Span::styled(
                        format!("   [{}]", app.audio_label),
                        Style::default().fg(colors.info),
                    ),
                ]),
                ratio,
                format!(
                    "{:02}:{:02}/{:02}:{:02}  vol {:.0}%",
                    pos.as_secs() / 60,
                    pos.as_secs() % 60,
                    total / 60_000,
                    (total / 1000) % 60,
                    app.player.volume() * 100.0
                ),
            )
        }
        None => (
            Line::from(Span::styled(
                " Nothing playing",
                Style::default().fg(colors.dim),
            )),
            0.0,
            format!("vol {:.0}%", app.player.volume() * 100.0),
        ),
    };

    let block = Block::default().borders(Borders::ALL).title(" Now Playing ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(1), Constraint::Length(1)])
        .split(inner);
    app.rects.now_playing = parts[0];
    app.rects.gauge = parts[1];
    f.render_widget(Paragraph::new(line), parts[0]);
    f.render_widget(
        Gauge::default()
            .gauge_style(Style::default().fg(colors.accent).bg(colors.bar_bg))
            .ratio(ratio)
            .label(label),
        parts[1],
    );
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
    let (key_v1, key_v2, key_v3) = (k(&keys.view_search), k(&keys.view_playlists), k(&keys.view_queue));
    let area = centered_rect(60, 60, f.area());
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
            "{}/{}/{}   search results / playlists / queue",
            key_v1, key_v2, key_v3
        )),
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
        Line::from("click row       select item"),
        Line::from("double-click    play track / open playlist"),
        Line::from("scroll wheel    move selection"),
        Line::from("click search    type a query"),
        Line::from("click playing   pause / resume"),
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
        assert!((seek_ratio(g, 35) - 0.5).abs() < 1e-9);
        assert!((seek_ratio(g, 59) - 0.98).abs() < 1e-9);
        assert!((seek_ratio(g, 5) - 0.0).abs() < 1e-9);
        assert!((seek_ratio(g, 80) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn rect_contains_checks_bounds() {
        let r = rect(2, 3, 4, 5);
        let lr = LayoutRects { list: r, ..Default::default() };
        assert!(lr.contains(r, 2, 3));
        assert!(lr.contains(r, 5, 7));
        assert!(!lr.contains(r, 6, 7));
        assert!(!lr.contains(r, 5, 8));
        assert!(!lr.contains(r, 1, 3));
    }

    #[test]
    fn aligned_slice_keeps_tail() {
        assert_eq!(aligned_slice("hello", 10), vec!['h', 'e', 'l', 'l', 'o']);
        assert_eq!(aligned_slice("hello world", 5), vec!['w', 'o', 'r', 'l', 'd']);
    }
}
