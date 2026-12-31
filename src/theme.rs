use ratatui::style::Color;
use serde::{Deserialize, Serialize};

/// A color theme: named preset plus optional per-slot hex overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Theme {
    pub name: String,
    pub accent: Option<String>,
    pub highlight: Option<String>,
    pub info: Option<String>,
    pub fg: Option<String>,
    pub muted: Option<String>,
    pub dim: Option<String>,
    pub error: Option<String>,
    pub bar_bg: Option<String>,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            name: "default".into(),
            accent: None,
            highlight: None,
            info: None,
            fg: None,
            muted: None,
            dim: None,
            error: None,
            bar_bg: None,
        }
    }
}

/// Resolved ratatui colors for the current theme.
#[derive(Debug, Clone)]
pub struct ThemeColors {
    pub accent: Color,
    pub on_accent: Color,
    pub highlight: Color,
    pub info: Color,
    pub fg: Color,
    pub muted: Color,
    pub dim: Color,
    pub error: Color,
    pub bar_bg: Color,
}

pub const PRESETS: &[&str] = &[
    "default",
    "dracula",
    "nord",
    "gruvbox",
    "tokyo-night",
    "solarized",
    "rose-pine",
    "monochrome",
];

impl Theme {
    pub fn preset_names() -> &'static [&'static str] {
        PRESETS
    }

    pub fn next_preset(&mut self) {
        let cur = PRESETS.iter().position(|p| *p == self.name).unwrap_or(0);
        self.name = PRESETS[(cur + 1) % PRESETS.len()].to_string();
        self.clear_overrides();
    }

    pub fn prev_preset(&mut self) {
        let cur = PRESETS.iter().position(|p| *p == self.name).unwrap_or(0);
        self.name = PRESETS[(cur + PRESETS.len() - 1) % PRESETS.len()].to_string();
        self.clear_overrides();
    }

    pub fn clear_overrides(&mut self) {
        self.accent = None;
        self.highlight = None;
        self.info = None;
        self.fg = None;
        self.muted = None;
        self.dim = None;
        self.error = None;
        self.bar_bg = None;
    }

    pub fn resolved(&self) -> ThemeColors {
        let (accent, highlight, info, fg, muted, dim, error, bar_bg) = match self.name.as_str() {
            "dracula" => ("#bd93f9", "#ff79c6", "#8be9fd", "#f8f8f2", "#b8b8d4", "#6272a4", "#ff5555", "#44475a"),
            "nord" => ("#88c0d0", "#ebcb8b", "#81a1c1", "#eceff4", "#d8dee9", "#4c566a", "#bf616a", "#3b4252"),
            "gruvbox" => ("#b8bb26", "#fabd2f", "#83a598", "#ebdbb2", "#bdae93", "#665c54", "#fb4934", "#504945"),
            "tokyo-night" => ("#7aa2f7", "#e0af68", "#7dcfff", "#c0caf5", "#a9b1d6", "#565f89", "#f7768e", "#414868"),
            "solarized" => ("#2aa198", "#b58900", "#268bd2", "#eee8d5", "#93a1a1", "#657b83", "#dc322f", "#073642"),
            "rose-pine" => ("#c4a7e7", "#f4c4c4", "#9ccfd8", "#e0def4", "#b8b0cc", "#6e6a86", "#eb6f92", "#26233a"),
            "monochrome" => ("#ffffff", "#d0d0d0", "#a0a0a0", "#ffffff", "#a0a0a0", "#606060", "#ffffff", "#303030"),
            _ => ("#00af5f", "#e5af00", "#00afaf", "#ffffff", "#aaaaaa", "#666666", "#ff5f5f", "#3a3a3a"),
        };
        let pick = |override_hex: &Option<String>, fallback: &str| {
            override_hex
                .as_deref()
                .and_then(parse_hex)
                .unwrap_or_else(|| parse_hex(fallback).unwrap_or(Color::Reset))
        };
        ThemeColors {
            accent: pick(&self.accent, accent),
            on_accent: Color::Black,
            highlight: pick(&self.highlight, highlight),
            info: pick(&self.info, info),
            fg: pick(&self.fg, fg),
            muted: pick(&self.muted, muted),
            dim: pick(&self.dim, dim),
            error: pick(&self.error, error),
            bar_bg: pick(&self.bar_bg, bar_bg),
        }
    }
}

pub fn parse_hex(s: &str) -> Option<Color> {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&s[0..2], 16).ok()?;
    let g = u8::from_str_radix(&s[2..4], 16).ok()?;
    let b = u8::from_str_radix(&s[4..6], 16).ok()?;
    Some(Color::Rgb(r, g, b))
}

pub fn to_hex(c: Color) -> Option<String> {
    match c {
        Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_colors() {
        assert_eq!(parse_hex("#00af5f"), Some(Color::Rgb(0, 175, 95)));
        assert_eq!(parse_hex("ff79c6"), Some(Color::Rgb(255, 121, 198)));
        assert_eq!(parse_hex("#xyz"), None);
        assert_eq!(parse_hex("#12345"), None);
    }

    #[test]
    fn custom_overrides_apply() {
        let mut t = Theme {
            name: "dracula".into(),
            ..Default::default()
        };
        assert_eq!(t.resolved().accent, Color::Rgb(189, 147, 249));
        t.accent = Some("#112233".into());
        assert_eq!(t.resolved().accent, Color::Rgb(17, 34, 51));
        t.next_preset();
        assert_eq!(t.accent, None);
    }
}
