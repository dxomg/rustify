use ratatui::{
    layout::{Constraint, Direction, Layout},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
    Frame,
};

use crate::{
    config::{Action, Config, LyricsCase, LyricsFont, LineStyle, Source},
    theme::{self, ThemeColors},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    Theme,
    Lyrics,
    Audio,
    Ui,
    Cache,
    Integrations,
    Updates,
    Credits,
    Keys,
}

impl SettingsTab {
    pub const ALL: &'static [SettingsTab] = &[
        SettingsTab::Theme,
        SettingsTab::Lyrics,
        SettingsTab::Audio,
        SettingsTab::Ui,
        SettingsTab::Cache,
        SettingsTab::Integrations,
        SettingsTab::Updates,
        SettingsTab::Credits,
        SettingsTab::Keys,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Theme => "Theme",
            Self::Lyrics => "Lyrics",
            Self::Audio => "Audio",
            Self::Ui => "UI",
            Self::Cache => "Cache",
            Self::Integrations => "Integrations",
            Self::Updates => "Updates",
            Self::Credits => "Credits",
            Self::Keys => "Keys",
        }
    }

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        let i = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[(i + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextField {
    Accent,
    Highlight,
    Info,
    Fg,
    Muted,
    Dim,
    Error,
    BarBg,
    YtdlpFormat,
    DzmediaUrl,
    CacheLimit,
    DiscordClientId,
    StreamHeadroom,
}

impl TextField {
    pub fn label(self) -> &'static str {
        match self {
            Self::Accent => "accent color (#rrggbb)",
            Self::Highlight => "highlight color (#rrggbb)",
            Self::Info => "info color (#rrggbb)",
            Self::Fg => "foreground color (#rrggbb)",
            Self::Muted => "muted color (#rrggbb)",
            Self::Dim => "dim color (#rrggbb)",
            Self::Error => "error color (#rrggbb)",
            Self::BarBg => "bar background (#rrggbb)",
            Self::YtdlpFormat => "yt-dlp -f format",
            Self::DzmediaUrl => "dzmedia URL (blank = off)",
            Self::CacheLimit => "song cache limit (MB or GB, 0 = off)",
            Self::DiscordClientId => "Discord client ID (blank = built-in)",
            Self::StreamHeadroom => "stream headroom in MB (0 = off)",
        }
    }

    pub fn get(self, cfg: &Config) -> String {
        match self {
            Self::Accent => cfg.theme.accent.clone().unwrap_or_default(),
            Self::Highlight => cfg.theme.highlight.clone().unwrap_or_default(),
            Self::Info => cfg.theme.info.clone().unwrap_or_default(),
            Self::Fg => cfg.theme.fg.clone().unwrap_or_default(),
            Self::Muted => cfg.theme.muted.clone().unwrap_or_default(),
            Self::Dim => cfg.theme.dim.clone().unwrap_or_default(),
            Self::Error => cfg.theme.error.clone().unwrap_or_default(),
            Self::BarBg => cfg.theme.bar_bg.clone().unwrap_or_default(),
            Self::YtdlpFormat => cfg.ytdlp_format.clone().unwrap_or_default(),
            Self::DzmediaUrl => cfg.dzmedia_url.clone().unwrap_or_default(),
            Self::CacheLimit => crate::cache::format_size_mb(cfg.cache.max_songs_mb),
            Self::DiscordClientId => cfg.rich_presence.discord_client_id.clone().unwrap_or_default(),
            Self::StreamHeadroom => cfg.stream_headroom_mb.to_string(),
        }
    }

    pub fn set(self, cfg: &mut Config, value: String) {
        let value = value.trim().to_string();
        let opt = if value.is_empty() { None } else { Some(value) };
        match self {
            Self::Accent => cfg.theme.accent = opt,
            Self::Highlight => cfg.theme.highlight = opt,
            Self::Info => cfg.theme.info = opt,
            Self::Fg => cfg.theme.fg = opt,
            Self::Muted => cfg.theme.muted = opt,
            Self::Dim => cfg.theme.dim = opt,
            Self::Error => cfg.theme.error = opt,
            Self::BarBg => cfg.theme.bar_bg = opt,
            Self::YtdlpFormat => cfg.ytdlp_format = opt,
            Self::DzmediaUrl => cfg.dzmedia_url = opt,
            Self::CacheLimit => {
                cfg.cache.max_songs_mb =
                    opt.as_deref().and_then(crate::cache::parse_size_mb).unwrap_or(0);
                crate::cache::set_audio_limit(cfg.cache.max_songs_mb);
            }
            Self::DiscordClientId => cfg.rich_presence.discord_client_id = opt,
            Self::StreamHeadroom => {
                cfg.stream_headroom_mb = opt
                    .as_deref()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(cfg.stream_headroom_mb);
                crate::http_stream::set_headroom_mb(cfg.stream_headroom_mb);
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct SettingsState {
    pub tab: SettingsTab,
    pub selected: usize,
    pub rebind: Option<Action>,
    pub text_edit: Option<(TextField, String)>,
}

impl SettingsTab {
    pub fn rows(self) -> usize {
        match self {
            Self::Theme => 10,
            Self::Lyrics => 12,
            Self::Audio => 8,
            Self::Ui => 5,
            Self::Cache => 4,
            Self::Integrations => 2,
            Self::Updates => 4,
            Self::Credits => 4,
            Self::Keys => Action::ALL.len(),
        }
    }
}

fn row(cfg: &Config, tab: SettingsTab, idx: usize) -> Option<(String, String, Option<TextField>)> {
    let (label, value, field) = match tab {
        SettingsTab::Theme => {
            let presets = theme::Theme::preset_names();
            let cur = presets.iter().position(|p| *p == cfg.theme.name).unwrap_or(0);
            let rc = cfg.theme.resolved();
            match idx {
                0 => (
                    "theme preset".into(),
                    format!("{} ({}/{})", cfg.theme.name, cur + 1, presets.len()),
                    None,
                ),
                1 => ("accent".into(), color_display(&cfg.theme.accent, rc.accent), Some(TextField::Accent)),
                2 => ("highlight".into(), color_display(&cfg.theme.highlight, rc.highlight), Some(TextField::Highlight)),
                3 => ("info".into(), color_display(&cfg.theme.info, rc.info), Some(TextField::Info)),
                4 => ("foreground".into(), color_display(&cfg.theme.fg, rc.fg), Some(TextField::Fg)),
                5 => ("muted".into(), color_display(&cfg.theme.muted, rc.muted), Some(TextField::Muted)),
                6 => ("dim".into(), color_display(&cfg.theme.dim, rc.dim), Some(TextField::Dim)),
                7 => ("error".into(), color_display(&cfg.theme.error, rc.error), Some(TextField::Error)),
                8 => ("bar background".into(), color_display(&cfg.theme.bar_bg, rc.bar_bg), Some(TextField::BarBg)),
                9 => ("reset custom colors".into(), "(Enter)".into(), None),
                _ => return None,
            }
        }
        SettingsTab::Lyrics => {
            let l = &cfg.lyrics;
            match idx {
                0 => ("fetch lyrics".into(), on_off(l.enabled), None),
                1 => ("font".into(), l.font.to_string(), None),
                2 => ("line style".into(), l.line_style.to_string(), None),
                3 => ("letter case".into(), l.case.to_string(), None),
                4 => ("whole lines".into(), on_off(l.whole_lines), None),
                5 => ("show source".into(), on_off(l.show_source), None),
                6 => ("show title".into(), on_off(l.show_title), None),
                7 => ("visualizer".into(), on_off(l.visualizer), None),
                8 => ("context lines".into(), l.context_lines.to_string(), None),
                9 => ("sync offset (ms)".into(), format!("{:+} (, / .)", l.offset_ms), None),
                10 => ("provider 1".into(), cfg.lyrics.providers.first().cloned().unwrap_or_default(), None),
                11 => ("provider 2".into(), cfg.lyrics.providers.get(1).cloned().unwrap_or_default(), None),
                _ => return None,
            }
        }
        SettingsTab::Audio => match idx {
            0 => ("default source".into(), cfg.source.to_string(), None),
            1 => ("audio quality".into(), cfg.audio_quality.to_string(), None),
            2 => ("volume".into(), format!("{:.0}%", cfg.volume * 100.0), None),
            3 => ("auto advance".into(), on_off(cfg.auto_advance), None),
            4 => ("dzmedia URL".into(), cfg.dzmedia_url.clone().unwrap_or("(disabled)".into()), Some(TextField::DzmediaUrl)),
            5 => ("yt-dlp format".into(), cfg.ytdlp_format.clone().unwrap_or("(auto)".into()), Some(TextField::YtdlpFormat)),
            6 => ("ytm search prefix".into(), cfg.ytm_search_prefix.clone(), None),
            7 => (
                "stream headroom".into(),
                if cfg.stream_headroom_mb == 0 {
                    "off".into()
                } else {
                    format!("{} MB", cfg.stream_headroom_mb)
                },
                Some(TextField::StreamHeadroom),
            ),
            _ => return None,
        },
        SettingsTab::Ui => match idx {
            0 => ("main area width".into(), format!("{}%", cfg.ui.layout_split), None),
            1 => ("mouse support".into(), on_off(cfg.ui.mouse), None),
            2 => ("status bar".into(), on_off(cfg.ui.show_status_bar), None),
            3 => ("help hint".into(), on_off(cfg.ui.show_help_hint), None),
            4 => ("Spotify recommendations".into(), on_off(cfg.ui.show_recommendations), None),
            _ => return None,
        },
        SettingsTab::Cache => match idx {
            0 => (
                "song cache limit".into(),
                format!(
                    "{} ({} used, {} songs)",
                    crate::cache::format_size_mb(cfg.cache.max_songs_mb),
                    crate::cache::format_bytes(crate::cache::audio().usage_bytes()),
                    crate::cache::audio().file_count()
                ),
                Some(TextField::CacheLimit),
            ),
            1 => (
                "metadata TTL".into(),
                if cfg.cache.meta_ttl_hours == 0 {
                    "off".into()
                } else {
                    format!("{} hours", cfg.cache.meta_ttl_hours)
                },
                None,
            ),
            2 => ("clear song cache".into(), "(Enter)".into(), None),
            3 => (
                "clear metadata cache".into(),
                format!("({} entries)", crate::cache::meta().len()),
                None,
            ),
            _ => return None,
        },
        SettingsTab::Integrations => match idx {
            0 => (
                "Discord rich presence".into(),
                if cfg.rich_presence.enabled { "on" } else { "off" }.into(),
                None,
            ),
            1 => (
                "Discord client ID".into(),
                cfg.rich_presence
                    .discord_client_id
                    .clone()
                    .unwrap_or_else(|| "(built-in Spotify-style)".into()),
                Some(TextField::DiscordClientId),
            ),
            _ => return None,
        },
        SettingsTab::Updates => match idx {
            0 => ("update channel".into(), cfg.update_channel.as_str().into(), None),
            1 => ("auto-check on startup".into(), on_off(cfg.auto_check_updates), None),
            2 => ("check / install update".into(), "(Enter)".into(), None),
            3 => ("current version".into(), crate::config::version_with_commit(), None),
            _ => return None,
        },
        SettingsTab::Credits => match idx {
            0 => ("creator".into(), "dxomg".into(), None),
            1 => (
                "repository".into(),
                "https://github.com/dxomg/rustify".into(),
                None,
            ),
            2 => ("license".into(), "MIT".into(), None),
            3 => ("version".into(), crate::config::version_with_commit(), None),
            _ => return None,
        },
        SettingsTab::Keys => {
            let action = Action::ALL.get(idx)?;
            (action.label().to_string(), cfg.keys.get(*action).to_string(), None)
        }
    };
    Some((label, value, field))
}

fn color_display(v: &Option<String>, resolved: ratatui::style::Color) -> String {
    match v {
        Some(hex) => hex.clone(),
        None => match theme::to_hex(resolved) {
            Some(hex) => format!("{hex} (preset)"),
            None => "(preset)".into(),
        },
    }
}

fn on_off(v: bool) -> String {
    if v { "on" } else { "off" }.to_string()
}

/// Cycle a setting by `dir` (+1 / -1). Returns `Some(text_field)` when Enter
/// should open a text-input prompt for that row.
pub fn cycle(cfg: &mut Config, tab: SettingsTab, idx: usize, dir: i32) -> Option<TextField> {
    let Some((_, _, field)) = row(cfg, tab, idx) else {
        return None;
    };
    match tab {
        SettingsTab::Theme => match idx {
            0 => {
                if dir > 0 {
                    cfg.theme.next_preset();
                } else {
                    cfg.theme.prev_preset();
                }
                None
            }
            9 => {
                cfg.theme.clear_overrides();
                None
            }
            _ => field,
        },
        SettingsTab::Lyrics => {
            let l = &mut cfg.lyrics;
            match idx {
                0 => l.enabled = !l.enabled,
                1 => l.font = if dir > 0 { l.font.next() } else { prev_font(l.font) },
                2 => l.line_style = if dir > 0 { l.line_style.next() } else { prev_style(l.line_style) },
                3 => l.case = if dir > 0 { l.case.next() } else { prev_case(l.case) },
                4 => l.whole_lines = !l.whole_lines,
                5 => l.show_source = !l.show_source,
                6 => l.show_title = !l.show_title,
                7 => l.visualizer = !l.visualizer,
                8 => l.context_lines = (l.context_lines as i32 + dir).clamp(0, 20) as u16,
                9 => l.offset_ms = (l.offset_ms + dir as i64 * 100).clamp(-10_000, 10_000),
                10 | 11 => {
                    let i = idx - 10;
                    if let Some(p) = l.providers.get_mut(i) {
                        *p = if p == "deezer" { "lrclib" } else { "deezer" }.into();
                    }
                }
                _ => {}
            }
            None
        }
        SettingsTab::Audio => match idx {
            0 => {
                let order = [Source::Auto, Source::Deezer, Source::Ytm, Source::Preview];
                let cur = order.iter().position(|s| *s == cfg.source).unwrap_or(0);
                cfg.source = order[(cur as i32 + dir).rem_euclid(order.len() as i32) as usize];
                None
            }
            1 => {
                cfg.audio_quality = if dir > 0 { cfg.audio_quality.next() } else { cfg.audio_quality.prev() };
                None
            }
            2 => {
                cfg.volume = (cfg.volume + dir as f32 * 0.05).clamp(0.0, 1.0);
                None
            }
            3 => {
                cfg.auto_advance = !cfg.auto_advance;
                None
            }
            7 => {
                cfg.stream_headroom_mb =
                    (cfg.stream_headroom_mb as i64 + dir as i64 * 4).clamp(0, 128) as u64;
                crate::http_stream::set_headroom_mb(cfg.stream_headroom_mb);
                None
            }
            6 => {
                cfg.ytm_search_prefix = if cfg.ytm_search_prefix == "ytsearch1" {
                    "ytmusicsearch1".into()
                } else {
                    "ytsearch1".into()
                };
                None
            }
            _ => field,
        },
        SettingsTab::Ui => {
            let u = &mut cfg.ui;
            match idx {
                0 => u.layout_split = (u.layout_split as i32 + dir * 5).clamp(40, 85) as u16,
                1 => u.mouse = !u.mouse,
                2 => u.show_status_bar = !u.show_status_bar,
                3 => u.show_help_hint = !u.show_help_hint,
                4 => u.show_recommendations = !u.show_recommendations,
                _ => {}
            }
            None
        }
        SettingsTab::Cache => match idx {
            1 => {
                cfg.cache.meta_ttl_hours =
                    (cfg.cache.meta_ttl_hours as i64 + dir as i64 * 6).clamp(0, 720) as u64;
                None
            }
            2 => {
                crate::cache::audio().clear();
                None
            }
            3 => {
                crate::cache::meta().invalidate(None);
                None
            }
            _ => field,
        },
        SettingsTab::Integrations => {
            if idx == 0 {
                cfg.rich_presence.enabled = !cfg.rich_presence.enabled;
            }
            None
        }
        SettingsTab::Updates => {
            match idx {
                0 => cfg.update_channel = cfg.update_channel.next(),
                1 => cfg.auto_check_updates = !cfg.auto_check_updates,
                _ => {}
            }
            None
        }
        SettingsTab::Credits | SettingsTab::Keys => None,
    }
}

fn prev_font(f: LyricsFont) -> LyricsFont {
    match f {
        LyricsFont::Block => LyricsFont::Normal,
        LyricsFont::Normal => LyricsFont::Compact,
        LyricsFont::Compact => LyricsFont::Block,
    }
}
fn prev_style(s: LineStyle) -> LineStyle {
    match s {
        LineStyle::Highlight => LineStyle::Plain,
        LineStyle::Reveal => LineStyle::Highlight,
        LineStyle::Brighten => LineStyle::Reveal,
        LineStyle::Plain => LineStyle::Brighten,
    }
}
fn prev_case(c: LyricsCase) -> LyricsCase {
    match c {
        LyricsCase::AsWritten => LyricsCase::Upper,
        LyricsCase::Lower => LyricsCase::AsWritten,
        LyricsCase::Upper => LyricsCase::Lower,
    }
}

/// Settings popup uses this vertical layout; shared with mouse hit-testing.
pub fn layout_chunks(area: ratatui::layout::Rect) -> Vec<ratatui::layout::Rect> {
    Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(3), Constraint::Min(5), Constraint::Length(2)])
        .split(area)
        .to_vec()
}

/// Return the tab clicked in the tab strip (row 0 of the settings popup).
pub fn tab_at(tab_area: ratatui::layout::Rect, col: u16) -> Option<SettingsTab> {
    let inner = Block::default().borders(Borders::ALL).inner(tab_area);
    if col < inner.x || col >= inner.x + inner.width {
        return None;
    }
    let mut x = inner.x;
    for tab in SettingsTab::ALL {
        let w = tab.title().chars().count() as u16 + 2;
        if col < x + w {
            return Some(*tab);
        }
        x += w;
    }
    None
}

/// Return the settings row index clicked in the list area.
pub fn row_at(
    list_area: ratatui::layout::Rect,
    selected: usize,
    count: usize,
    row: u16,
) -> Option<usize> {
    let inner = Block::default().borders(Borders::ALL).inner(list_area);
    if row < inner.y || row >= inner.y + inner.height {
        return None;
    }
    let visible = inner.height.max(1) as usize;
    let start = selected.saturating_sub(visible.saturating_sub(1) / 2);
    let idx = start + (row - inner.y) as usize;
    (idx < count).then_some(idx)
}

pub fn draw(
    f: &mut Frame,
    cfg: &Config,
    state: &SettingsState,
    colors: &ThemeColors,
    status: &str,
    status_error: bool,
) {
    let area = f.area();
    f.render_widget(Clear, area);
    let chunks = layout_chunks(area);

    let mut tabs = Vec::new();
    for tab in SettingsTab::ALL {
        let style = if *tab == state.tab {
            Style::default()
                .fg(colors.on_accent)
                .bg(colors.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.muted)
        };
        tabs.push(Span::styled(format!(" {} ", tab.title()), style));
    }
    f.render_widget(
        Paragraph::new(Line::from(tabs)).block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Settings "),
        ),
        chunks[0],
    );

    let inner = Block::default().borders(Borders::ALL).inner(chunks[1]);
    let count = state.tab.rows();
    let visible = inner.height.max(1) as usize;
    let start = state.selected.saturating_sub(visible.saturating_sub(1) / 2);
    let end = (start + visible).min(count);
    let mut lines = Vec::new();
    for idx in start..end {
        let Some((label, value, _)) = row(cfg, state.tab, idx) else {
            continue;
        };
        let selected = idx == state.selected;
        let prefix = if selected { "> " } else { "  " };
        let value_style = if selected {
            Style::default().fg(colors.highlight).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.fg)
        };
        let label_style = if selected {
            Style::default().fg(colors.accent).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(colors.muted)
        };
        lines.push(Line::from(vec![
            Span::styled(prefix, label_style),
            Span::styled(format!("{label:<24}"), label_style),
            Span::styled(format!(" {value}"), value_style),
        ]));
    }
    f.render_widget(Paragraph::new(lines), chunks[1]);

    let footer = if let Some(action) = state.rebind {
        format!(" Press a new key for “{}” (Esc to cancel) ", action.label())
    } else if let Some((field, value)) = &state.text_edit {
        format!(" {}: {value}█  (Enter to apply, Esc to cancel) ", field.label())
    } else if !status.is_empty() {
        format!(" {status}   |   ←/→ change   Tab next section   Esc close ")
    } else {
        " ←/→ or +/- change   Enter edit   Tab next section   Esc close   saved automatically ".into()
    };
    let footer_color = if status_error { colors.error } else { colors.info };
    f.render_widget(
        Paragraph::new(Line::from(Span::styled(footer, Style::default().fg(footer_color)))),
        chunks[2],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AudioQuality, LyricsFont};

    #[test]
    fn cycling_theme_presets_and_colors() {
        let mut cfg = Config::default();
        assert_eq!(cfg.theme.name, "default");
        assert_eq!(cycle(&mut cfg, SettingsTab::Theme, 0, 1), None);
        assert_eq!(cfg.theme.name, "dracula");
        assert_eq!(cfg.theme.resolved().accent, theme::parse_hex("#bd93f9").unwrap());
        assert_eq!(cycle(&mut cfg, SettingsTab::Theme, 1, 1), Some(TextField::Accent));
        TextField::Accent.set(&mut cfg, "#112233".into());
        assert_eq!(cfg.theme.accent.as_deref(), Some("#112233"));
        assert_eq!(cfg.theme.resolved().accent, theme::parse_hex("#112233").unwrap());
        assert_eq!(cycle(&mut cfg, SettingsTab::Theme, 9, 1), None);
        assert_eq!(cfg.theme.accent, None);
    }

    #[test]
    fn cycling_lyrics_and_audio_settings() {
        let mut cfg = Config::default();
        assert_eq!(cfg.lyrics.font, LyricsFont::Block);
        assert_eq!(cycle(&mut cfg, SettingsTab::Lyrics, 1, 1), None);
        assert_eq!(cfg.lyrics.font, LyricsFont::Compact);
        assert_eq!(cycle(&mut cfg, SettingsTab::Lyrics, 1, 1), None);
        assert_eq!(cfg.lyrics.font, LyricsFont::Normal);
        assert_eq!(cycle(&mut cfg, SettingsTab::Lyrics, 7, 1), None);
        assert!(!cfg.lyrics.visualizer);
        assert_eq!(cycle(&mut cfg, SettingsTab::Lyrics, 9, 1), None);
        assert_eq!(cfg.lyrics.offset_ms, 100);
        assert_eq!(cycle(&mut cfg, SettingsTab::Lyrics, 10, 1), None);
        assert_eq!(cfg.lyrics.providers.first().map(String::as_str), Some("lrclib"));
        assert_eq!(cycle(&mut cfg, SettingsTab::Audio, 1, 1), None);
        assert_eq!(cfg.audio_quality, AudioQuality::Best);
        assert_eq!(cycle(&mut cfg, SettingsTab::Ui, 0, 1), None);
        assert_eq!(cfg.ui.layout_split, 73);
    }

    #[test]
    fn mouse_hit_testing_maps_tabs_and_rows() {
        use ratatui::layout::Rect;
        let tab_area = Rect::new(0, 0, 100, 3);
        assert_eq!(tab_at(tab_area, 2), Some(SettingsTab::Theme));
        assert_eq!(tab_at(tab_area, 90), None);
        let list_area = Rect::new(0, 3, 100, 10);
        assert_eq!(row_at(list_area, 0, 4, 4), Some(0));
        assert_eq!(row_at(list_area, 0, 4, 5), Some(1));
        assert_eq!(row_at(list_area, 0, 4, 7), Some(3));
        assert_eq!(row_at(list_area, 0, 4, 8), None);
    }

    #[test]
    fn credits_shows_creator_and_repo() {
        let cfg = Config::default();
        assert_eq!(row(&cfg, SettingsTab::Credits, 0).map(|(l, v, _)| (l, v)), Some(("creator".into(), "dxomg".into())));
        assert_eq!(
            row(&cfg, SettingsTab::Credits, 1).map(|(l, v, _)| (l, v)),
            Some(("repository".into(), "https://github.com/dxomg/rustify".into()))
        );
    }

    #[test]
    fn tab_navigation_wraps() {
        assert_eq!(SettingsTab::Theme.prev(), SettingsTab::Keys);
        assert_eq!(SettingsTab::Keys.next(), SettingsTab::Theme);
        for tab in SettingsTab::ALL {
            assert!(tab.rows() > 0);
        }
    }
}


