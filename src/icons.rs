use std::sync::OnceLock;

/// Icons chosen for the current terminal font. Each field holds the first
/// candidate whose glyph is present in the font (or an ASCII fallback).
#[derive(Debug, Clone, Copy)]
pub struct Icons {
    pub prev: &'static str,
    pub play: &'static str,
    pub pause: &'static str,
    pub next: &'static str,
    pub liked: &'static str,
    pub playlist: &'static str,
    pub selected: &'static str,
    pub playing: &'static str,
    pub search: &'static str,
    pub brand: &'static str,
}

/// Ordered candidates per icon slot (first supported glyph wins).
const PREV: &[&str] = &["⏮", "|◀", "|<"];
const PLAY: &[&str] = &["▶", ">"];
const PAUSE: &[&str] = &["⏸", "||"];
const NEXT: &[&str] = &["⏭", "▶|", ">|"];
const LIKED: &[&str] = &["♥", "<3"];
const PLAYLIST: &[&str] = &["♫", "♪", "*"];
const SELECTED: &[&str] = &["▸", ">"];
const PLAYING: &[&str] = &["▶", ">"];
const SEARCH: &[&str] = &["⌕", ">"];
const BRAND: &[&str] = &["♪", "*"];

fn pick(candidates: &'static [&'static str], has: &impl Fn(char) -> bool) -> &'static str {
    candidates
        .iter()
        .copied()
        .find(|s| s.chars().all(has))
        .unwrap_or_else(|| *candidates.last().unwrap())
}

impl Icons {
    /// Build icons from a glyph-coverage predicate.
    pub fn from_coverage(has: impl Fn(char) -> bool) -> Self {
        Self {
            prev: pick(PREV, &has),
            play: pick(PLAY, &has),
            pause: pick(PAUSE, &has),
            next: pick(NEXT, &has),
            liked: pick(LIKED, &has),
            playlist: pick(PLAYLIST, &has),
            selected: pick(SELECTED, &has),
            playing: pick(PLAYING, &has),
            search: pick(SEARCH, &has),
            brand: pick(BRAND, &has),
        }
    }
}

pub fn icons() -> &'static Icons {
    static ICONS: OnceLock<Icons> = OnceLock::new();
    ICONS.get_or_init(|| match active_font_data() {
        Some(data) => Icons::from_coverage(|c| font_has_glyph(&data, c)),
        None => Icons::from_coverage(|_| false),
    })
}

/// Whether a TrueType/OpenType font blob contains a glyph for `c`.
fn font_has_glyph(data: &[u8], c: char) -> bool {
    let Ok(face) = ttf_parser::Face::parse(data, 0) else {
        return false;
    };
    face.glyph_index(c).is_some()
}

/// Load the active terminal font file so we can inspect its cmap table.
#[cfg(windows)]
fn active_font_data() -> Option<Vec<u8>> {
    let face = win_console_font_face()?;
    let mut candidates = Vec::new();
    let fonts_dir = std::path::PathBuf::from(
        std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()),
    )
    .join("Fonts");
    if let Some(file) = win_font_file_for_face(&face) {
        candidates.push(fonts_dir.join(file));
    }
    // Common Windows Terminal / conhost defaults as extra candidates.
    for file in ["CascadiaMono.ttf", "CascadiaCode.ttf", "consola.ttf"] {
        candidates.push(fonts_dir.join(file));
    }
    candidates
        .into_iter()
        .find_map(|p| std::fs::read(p).ok())
}

/// Query the current console font face via Win32 `GetCurrentConsoleFontEx`.
#[cfg(windows)]
fn win_console_font_face() -> Option<String> {
    #[repr(C)]
    struct ConsoleFontInfoEx {
        cb_size: u32,
        n_font: u32,
        dw_font_width: u16,
        dw_font_height: u16,
        font_family: u32,
        font_weight: u32,
        face_name: [u16; 32],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetCurrentConsoleFontEx(
            h_console_output: isize,
            b_maximum_window: i32,
            lp_console_font_info: *mut ConsoleFontInfoEx,
        ) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = 0xFFFFFFF5;
    unsafe {
        let mut info: ConsoleFontInfoEx = std::mem::zeroed();
        info.cb_size = std::mem::size_of::<ConsoleFontInfoEx>() as u32;
        if GetCurrentConsoleFontEx(GetStdHandle(STD_OUTPUT_HANDLE), 0, &mut info) == 0 {
            return None;
        }
        let face = info
            .face_name
            .iter()
            .copied()
            .take_while(|&u| u != 0)
            .collect::<Vec<u16>>();
        String::from_utf16(&face).ok().filter(|s| !s.is_empty())
    }
}

/// Resolve a font face name to its file name via the Windows Fonts registry.
#[cfg(windows)]
fn win_font_file_for_face(face: &str) -> Option<String> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;

    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            h_key: isize,
            lp_sub_key: *const u16,
            ul_options: u32,
            sam_desired: u32,
            ph_key: *mut isize,
        ) -> i32;
        fn RegQueryValueExW(
            h_key: isize,
            lp_value_name: *const u16,
            lp_reserved: *mut u32,
            lp_type: *mut u32,
            lp_data: *mut u8,
            lpcb_data: *mut u32,
        ) -> i32;
        fn RegCloseKey(h_key: isize) -> i32;
    }
    const HKEY_LOCAL_MACHINE: isize = 0x8000_0002usize as isize;
    const KEY_READ: u32 = 0x0002_0019;
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\Fonts"
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut key = 0isize;
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let mut found = None;
        for suffix in [" (TrueType)", " (OpenType)", ""] {
            let name: Vec<u16> = format!("{face}{suffix}")
                .encode_utf16()
                .chain(Some(0))
                .collect();
            let mut ty = 0u32;
            let mut size = 0u32;
            if RegQueryValueExW(key, name.as_ptr(), std::ptr::null_mut(), &mut ty, std::ptr::null_mut(), &mut size)
                == 0
                && size > 0
            {
                let mut buf = vec![0u8; size as usize];
                if RegQueryValueExW(key, name.as_ptr(), std::ptr::null_mut(), &mut ty, buf.as_mut_ptr(), &mut size) == 0 {
                    let units: Vec<u16> = buf
                        .chunks_exact(2)
                        .map(|b| u16::from_le_bytes([b[0], b[1]]))
                        .take_while(|&u| u != 0)
                        .collect();
                    found = Some(OsString::from_wide(&units).to_string_lossy().into_owned());
                    break;
                }
            }
        }
        RegCloseKey(key);
        found
    }
}

/// On Unix, ask fontconfig which monospace font is active, then read its file.
#[cfg(not(windows))]
fn active_font_data() -> Option<Vec<u8>> {
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{file}", "monospace"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let path = String::from_utf8(output.stdout).ok()?;
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    std::fs::read(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_coverage_selects_unicode_icons() {
        let icons = Icons::from_coverage(|_| true);
        assert_eq!(icons.prev, "⏮");
        assert_eq!(icons.play, "▶");
        assert_eq!(icons.pause, "⏸");
        assert_eq!(icons.next, "⏭");
        assert_eq!(icons.liked, "♥");
        assert_eq!(icons.selected, "▸");
    }

    #[test]
    fn no_coverage_falls_back_to_ascii() {
        let icons = Icons::from_coverage(|_| false);
        assert_eq!(icons.prev, "|<");
        assert_eq!(icons.play, ">");
        assert_eq!(icons.pause, "||");
        assert_eq!(icons.next, ">|");
        assert_eq!(icons.liked, "<3");
        assert_eq!(icons.playlist, "*");
    }

    #[test]
    fn probe_actual_terminal_font() {
        let ic = icons();
        eprintln!(
            "probed icons: prev={} play={} pause={} next={} liked={} playlist={} selected={} search={}",
            ic.prev, ic.play, ic.pause, ic.next, ic.liked, ic.playlist, ic.selected, ic.search
        );
        #[cfg(windows)]
        if let Some(file) = win_font_file_for_face("Consolas") {
            let path = std::path::PathBuf::from(
                std::env::var_os("WINDIR").unwrap_or_else(|| "C:\\Windows".into()),
            )
            .join("Fonts")
            .join(file);
            if let Ok(data) = std::fs::read(path) {
                let ic = Icons::from_coverage(|c| font_has_glyph(&data, c));
                eprintln!(
                    "Consolas icons: prev={} play={} pause={} next={} liked={} playlist={} selected={} search={}",
                    ic.prev, ic.play, ic.pause, ic.next, ic.liked, ic.playlist, ic.selected, ic.search
                );
            }
        }
    }

    #[test]
    fn partial_coverage_mixes_unicode_and_ascii() {
        let icons = Icons::from_coverage(|c| matches!(c, '♥' | '▶' | '▸'));
        assert_eq!(icons.liked, "♥");
        assert_eq!(icons.play, "▶");
        assert_eq!(icons.selected, "▸");
        assert_eq!(icons.prev, "|<");
        assert_eq!(icons.pause, "||");
        assert_eq!(icons.next, ">|");
    }
}
