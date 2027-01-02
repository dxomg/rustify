# rustify

[![Build](https://github.com/dxomg/rustify/actions/workflows/build.yml/badge.svg)](https://github.com/dxomg/rustify/actions/workflows/build.yml)

A tiny Rust **TUI** music player: **Spotify for login + metadata**, **Deezer / YouTube Music for audio**, with a built-in audio-only player (rodio / Symphonia). No video, no Spotify audio decryption.

Inspired by [librespot](https://github.com/librespot-org/librespot), [echo-deezer-extension](https://github.com/LuftVerbot/echo-deezer-extension), and [Eco-Youtube_Music](https://github.com/Abhishek890/Eco-Youtube_Music).

```
Spotify (librespot-oauth PKCE + librespot spclient) ──► title / artist / album / ISRC / playlists / Liked Songs / search
                              │
                              ├─► Deezer official API ──► 30s preview MP3 (catalogue lookup)
                              ├─► public Deezer proxies ──► full-length FLAC/MP3
                              └─► public Invidious / Piped proxies ──► full-length audio-only stream
                                        │
                                        ▼
                                 rodio (audio output)
```

Spotify metadata is read through librespot's own `spclient` protocol rather than
`api.spotify.com`, so **Free and Premium accounts both work** and the shared
Web API client ID's 429 rate limits don't apply. `vendor/librespot-core` is a
small local patch of `librespot-core 0.8.0` that removes its `exit(1)` on
non-Premium accounts (this client never plays Spotify audio).

## Requirements

- **Spotify account** (Free or Premium).
- **No external tools to install** — full-length Deezer and YouTube Music audio are streamed through **public community proxy instances** discovered automatically from public registries; rustify never connects directly to youtube.com or googlevideo.com for audio. The best recently working proxies are remembered in `<config>/deezer_proxies.json` and `<config>/yt_proxies.json`.
- Rust toolchain (1.85+). On Windows, either MSVC Build Tools or the GNU toolchain plus MinGW `dlltool.exe`.

## Build

```sh
cargo build --release
```

> Note for this workspace: no MSVC linker is installed, so builds here use
> `cargo +stable-x86_64-pc-windows-gnu build` with
> `RUSTFLAGS="-C linker=rust-lld.exe"` and MinGW binutils' `dlltool.exe`
> on `PATH` (extracted under `%LOCALAPPDATA%\rustify-tools\mingw64\bin`).
> `Cargo.lock` pins `vergen = 9.0.6` for `librespot-core`'s build script.
> `RUST_LOG=info` shows Spotify/HTTP diagnostics.

## First run

```sh
rustify login   # opens Spotify's OAuth PKCE consent page in your browser
rustify         # launches the full-screen TUI
```

`rustify login` stores the OAuth access + refresh token in your platform config
directory (`%APPDATA%\rustify\config\auth.json` on Windows,
`~/.config/rustify/auth.json` on Linux/macOS), refreshes it automatically, and
also caches reusable librespot credentials (`credentials.json`).

Alternatives:
- `rustify login --token <spotify_access_token>`
- `rustify login --client-id <id>` (if you have your own Spotify OAuth app; its redirect URI must match `http://127.0.0.1:8989/login`)

Other utility commands: `rustify logout`, `rustify whoami`, `rustify config`.

## TUI layout

Inspired by the Spotify desktop app: a narrow left navigation/library rail, a
wide center home/search/track pane, a right "Now Playing + Lyrics preview"
sidebar, and a full-width bottom player bar.

```
┌────────────┬──────────────────────────────────────────┬────────────────┐
│ rustify *  │ > What do you want to play?       (/)     │ ┌ Now Playing ┐ │
│ h   Home   ├──────────────────────────────────────────┤ │  block text  │ │
│ 6   For You│ All For You Search Playlists Queue       │ │  cover art   │ │
│ /   Search │ Good evening — Quick access              │ │ Track Name   │ │
│ 2   Playli │ ┌──────────┐ ┌──────────┐ ┌──────────┐   │ │ Artist       │ │
│ 3   Queue  │ │<3 Liked  │ │* Radio   │ │* Mix     │   │ └──────────────┘ │
│ 4   Artists│ └──────────┘ └──────────┘ └──────────┘   │ ┌ Lyrics prev ┐ │
│ 5   Albums │ + New playlist                           │ │ Active line  │ │
├────────────┤                                          │ │ Next line    │ │
│ Library    │                                          │ └──────────────┘ │
│ > <3 Liked │ ┌──────────┐ ┌──────────┐ ┌──────────┐   │ │ Active line  │ │
│   * Radio  │ │* Playlist│ │* Mix     │ │* Hits    │   │ │ Next line    │ │
│   * Mix    │ └──────────┘ └──────────┘ └──────────┘   │ └──────────────┘ │
└────────────┴──────────────────────────────────────────┴────────────────┘
┌───────────────────────────────────────────────────────────────────────┐
│ Playing                                                               │
│ Pensamientos Intrusivos <3          [ |< ] [ || ] [ >| ]  [L][Q][S][?] │
│ Kali Uchis                                      auto / high [========--]│
│ ██████████████████████████████ 1:35 / 3:12                            │
└───────────────────────────────────────────────────────────────────────┘
  Status message   |   S settings   l lyrics   ? help
```

Icons are chosen by probing the active terminal font's glyph coverage at
startup (`ttf-parser` reads the console font on Windows or `fc-match` on Unix):
Unicode media symbols are used when the font contains them, with per-icon ASCII
fallbacks so no tofu boxes appear.

The Home view shows a quick-access grid of your playlists plus a tips card;
click a card to open it, or click **+ New playlist** in the left rail to create
a Spotify playlist. **Liked Songs** is always listed first, followed by playlists
from your Spotify rootlist. The right sidebar shows block-letter "cover art",
track info, and a live synced lyrics preview (click it or press `l` to expand to
full-screen lyrics).

### For You / Made For You (`6`)

Spotify's personalized discovery feed via pathfinder's `home` query: **Made For
You / Daily Mixes**, **Your top mixes**, **Release Radar**, **New Music Friday**,
recommended stations, and more. Use `←`/`→` (or `[` / `]`) or click a section tab
to switch sections, then `Enter` or click a card to open the mix, album, playlist,
or artist. Hide the entire view and its nav/chip entries with
**Settings → UI → Spotify recommendations**.

### Exploring Spotify & managing your library

- **Song radio** (`R`): Spotify's track-seeded radio (50 recommended tracks) via librespot's `context-resolve`.
- **Artists & albums** (`A` / `E` on a track, `4` / `5` for followed artists and saved albums): `Artist::get` shows top tracks + album/single releases (`Tab` switches between them); `Album::get` shows full album tracklists.
- **Liked Songs & playlists** (`L`, `C`, `M`, `D`, `I`, `X`, or `m` for the context menu): like/unlike tracks, create/rename/delete playlists, add tracks to a playlist, remove tracks from a playlist or Liked Songs.

> Playlist and library **write** operations (like/unlike, create/rename/delete
> playlists, add/remove tracks) go through librespot's `spclient` and Spotify's
> pathfinder GraphQL mutations using your existing session's client-token — no
> extra OAuth scopes, no re-login, and no Web API 429 limits.

## Keybindings

| Key | Action |
| --- | --- |
| `/` | Focus Spotify search input (`Enter` searches songs, artists, and playlists; `Esc` cancels) |
| `Enter` | Play selected track, or open selected playlist / Liked Songs |
| `a` | Append selected track to the queue |
| `h` / `6` / `1` / `2` / `3` / `4` / `5` | Home / For You (Daily Mixes & top mixes) / Search results / Playlists / Queue / Artists / Albums |
| `Enter` (in Artist view) | `Tab` switches Top Tracks ↔ Albums; `Enter` opens an album |
| `Tab` | Switch pane focus between list and queue |
| `j`/`k` or `↑`/`↓` | Move selection |
| `Space` | Pause / resume |
| `n` / `s` | Next track / stop |
| `+` / `-` | Volume up / down |
| `r` | Cycle audio source (`auto` → `deezer` → `ytm` → `preview`) and reload the current track |
| `Q` | Cycle audio quality (`low` → `medium` → `high` → `best`), saved to config, and reload the current track |
| `l` | Toggle synced lyrics view (`Esc` or click to close) |
| `,` / `.` / `0` | Lyrics sync −100 ms / +100 ms / reset (in lyrics view) |
| `R` / `A` / `E` | Song radio / Artist / Album of the selected track |
| `L` | Like or unlike the selected track |
| `C` / `M` / `D` | Create / rename / delete a playlist |
| `I` / `X` | Add selected track to a playlist / remove track from current playlist or Liked Songs |
| `m` | Context menu for the selected track or playlist |
| `F` | Invalidate metadata cache and refresh the current view |
| `U` | Check for an update, or download/verify/install a discovered update |
| Media keys | Play/Pause, Next, Previous, Stop, Volume Up/Down (global hotkeys on Windows; MPRIS2 on Linux) |
| `S` | Open the settings menu |
| `?` | Toggle help overlay |
| `q` | Quit |

Every key above (except the built-in `j`/`k` aliases) can be rebound in the
**Keys** tab of the settings menu; changes are saved to `config.json` immediately.

### Mouse

| Action | Effect |
| --- | --- |
| Click a row, Home card, or For You card | Play the track / open the playlist or mix (like Spotify) |
| Click `+ New playlist` | Create a new Spotify playlist |
| Click a For You section tab | Switch between Made For You, Your top mixes, etc. |
| Scroll wheel | Move selection in the hovered pane |
| Click the search box | Focus search input and type |
| Click the transport buttons | Restart / pause-resume / next track |
| Click `[L]` `[Q]` `[S]` `[?]` | Lyrics / queue / settings / help |
| Click or drag the volume bar | Set playback volume |
| Click the right sidebar | Open the full-screen lyrics view |
| Click or drag the progress bar | Seek within the current track |
| Right-click a track / card / library row / player bar | Open a context menu with actions for that item (play, like, queue, radio, artist, album, playlist management) |
| Click anywhere | Close the help overlay or lyrics view |

Source strategies:
- `auto` (default): dzmedia full-track proxy → your configured Deezer full-track endpoint → public YouTube Music proxies → official Deezer 30s preview.
- `deezer`: dzmedia full-track proxy → your configured Deezer full-track endpoint → official Deezer 30s preview.
- `ytm`: YouTube Music via public Invidious/Piped proxies only (no direct YouTube connection).
- `preview`: official Deezer 30s preview only (no proxies or dzmedia needed).

## Optional: full-length Deezer audio

Deezer's public API only provides **30-second previews** without Deezer authentication. The Echo Deezer extension gets full FLAC/320k streams from a third-party `dzmedia` server; rustify ships one out of the box.

### Public Deezer proxies (default, no setup needed)

If you are using a public proxy, no account or token is required. The built-in
`dzmedia_url` (default `https://lufts-dzmedia.fly.dev`) is tried first, followed
by a rotating pool of public Deezer proxies discovered from the ArchiveTune/Natune
Source Pool feed (`/api/instances/deezer`) plus built-in community endpoints:

- **dzmedia `/get_url`**: `POST {base}/get_url` with Deezer track IDs + preferred formats, returning DPAPI-encrypted (`BF_CBC_STRIPE`) or plain CDN URLs.
- **Already-decrypted stream instances**: `GET {base}/stream/?isrc={isrc}`, `/stream/{id}`, `/stream?i={isrc}`, or `/dl/{isrc}` — verified by checking the first 16 bytes for FLAC/MP3 audio magic.

Working instances and their working API shape are remembered in
`<config>/deezer_proxies.json` so subsequent tracks resolve immediately. You can
add your own proxy base URLs in `config.json`:

```json
{
  "dzmedia_url": "https://lufts-dzmedia.fly.dev",
  "deezer_instances": ["https://your-proxy.example"]
}
```

Set `dzmedia_url` to `null` to skip the preferred instance and let the discovered
pool handle everything. Quality is mapped from `audio_quality` (low → MP3_64,
medium → MP3_128, high → MP3_320, best → FLAC/MP3_320).

### Custom Deezer endpoint

If you operate your own Deezer stream resolver, configure a URL template in `config.json`:

```json
{
  "deezer_full_url_template": "https://your-server.example/track/{id}?token={token}",
  "deezer_token": "your-token"
}
```

Placeholders: `{id}`, `{token}`, `{title}`, `{artist}`, `{isrc}`, `{quality}` (URL-encoded; `quality` is `128`, `320`, or `flac` depending on `audio_quality`).
The endpoint should return either a JSON object with a `"url"` (or `"stream_url"`) field or a plain stream URL. Track IDs come from Deezer's official search API, matched against the Spotify metadata by title, artist, and duration.

### Audio quality

Set `"audio_quality": "low" | "medium" | "high" | "best"` in `config.json`, or press `Q` in the TUI to cycle it (saved automatically):

| Quality | YouTube Music (proxied stream) | dzmedia formats | `{quality}` hint |
| --- | --- | --- | --- |
| `low` | lowest decodable ~48–84 kbps (Opus/WebM or AAC-LC) | `MP3_64` | `128` |
| `medium` | ≤ ~140 kbps (AAC-LC/Opus) | `MP3_128` | `320` |
| `high` (default) | ~110–190 kbps (AAC-LC/Opus) | `MP3_320`, `MP3_256` | `320` |
| `best` | highest bitrate (often Opus/WebM ~160–208 kbps) | `FLAC`, `MP3_320`, `MP3_256` | `flac` |

YouTube Music's Opus/WebM audio is played natively via Symphonia's Matroska
demuxer + the pure-Rust `opus-decoder` crate; AAC-LC m4a uses Symphonia's AAC
decoder. HE-AAC (`mp4a.40.5`) is explicitly skipped because it decodes to silence.

Deezer's official API always returns its fixed 30-second preview; quality settings apply to YouTube Music, dzmedia, and a configured Deezer full-track endpoint.

Other `config.json` keys: `spotify_client_id`, `oauth_port` (default `8989`), `dzmedia_url` (default `https://lufts-dzmedia.fly.dev`; set `null` to disable the preferred proxy), `deezer_instances` (extra public Deezer proxy base URLs), `volume` (`0.0`–`1.0`). Legacy `ytdlp_binary`, `ytdlp_format`, and `ytm_search_prefix` keys are ignored.

## Synced lyrics & visualizer

Press `l` while a track is playing to show full-screen synced lyrics modeled on
[mgtaco/terminal-lyrics](https://github.com/mgtaco/terminal-lyrics): giant 5x7
half-block (`▀ ▄ █`) letters showing the current word (or whole line), dim
context lines, and **cava-style spectrum bars** under the lyrics driven by the
live decoded PCM via a built-in FFT analyzer (no external cava or audio loopback
setup required). The source name and song title sit quietly in the bottom
corners.

Keys while the lyrics view is open:

| Key | Action |
| --- | --- |
| `f` | Cycle font: block → compact → mini (plain text) |
| `c` | Cycle case: lowercase → capitals → as written |
| `w` | One word at a time ↔ whole lines |
| `h` | Line style: highlight → reveal → brighten → plain |
| `v` | Toggle the spectrum visualizer |
| `s` / `t` | Toggle source / song title in the corners |
| `,` / `.` / `<` / `>` / `0` | Sync offset −100ms / +100ms / −1s / +1s / reset |
| `r` | Clear cache and re-fetch lyrics |
| `space` / `Esc` or `l` | Pause / close |

Lyrics are looked up automatically when a track starts (from Spotify title,
artist, album, and duration) and cached for the session.

Providers, in priority order (configurable via `lyrics.providers` or the **Lyrics** settings tab):
- **Deezer via lrcmux** (`api.lrcmux.dev/get`) — word-synced lyrics sourced from Musixmatch/Deezer, matched against track metadata and duration.
- **LRCLIB** (`lrclib.net/api/get` + `/api/search`) — line-synced LRC or plain lyrics when word timings aren't available.

Lyrics appearance and sync can be customized in the settings menu or in `config.json`:

```json
"lyrics": {
  "enabled": true,
  "font": "normal",
  "line_style": "highlight",
  "case": "as_written",
  "whole_lines": false,
  "show_source": true,
  "context_lines": 4,
  "offset_ms": 0,
  "providers": ["deezer", "lrclib"]
}
```

| Field | Values | Effect |
| --- | --- | --- |
| `font` | `normal`, `compact`, `block` | `block` renders giant half-block pixel letters (`▀ ▄ █`) for the active line |
| `line_style` | `highlight`, `reveal`, `brighten`, `plain` | `highlight`: sung words light up; `reveal`: upcoming words appear as sung; `brighten`: faint line that lights up word by word; `plain`: static line |
| `case` | `as_written`, `lower`, `upper` | Letter case of displayed lyrics |
| `whole_lines` | `true` / `false` | Highlight the whole active line instead of individual words |
| `context_lines` | `0`–`20` | Lines of context around the active line |
| `offset_ms` | `-10000`–`10000` | Global sync offset (default for songs without a tuned offset); `,` / `.` / `<` / `>` tune the current song and save it to `lyric_offsets.json`, `0` resets it to the global default |

## Customization (settings menu)

Press `S` to open the full-screen settings menu. Use `↑`/`↓` (or `j`/`k`) to
select a row, `←`/`→` (or `-`/`+`) to change it, `Enter` to edit a text/key
field, `Tab` / `Shift+Tab` to switch sections, and `Esc` to close. Every change
is applied live and saved to `config.json` automatically.

| Section | What you can customize |
| --- | --- |
| Theme | 8 presets (`default`, `dracula`, `nord`, `gruvbox`, `tokyo-night`, `solarized`, `rose-pine`, `monochrome`) plus per-slot `#rrggbb` overrides (`accent`, `highlight`, `info`, `fg`, `muted`, `dim`, `error`, `bar_bg`) and reset |
| Lyrics | Enable/disable, font, line style, case, whole-line mode, source label, context lines, sync offset, provider order |
| Audio | Default source, audio quality, volume, auto-advance, dzmedia URL, legacy yt-dlp format / YTM search prefix, stream headroom (MB) |
| UI | Main area width percentage (`40`–`85`), mouse support, status bar, help hint, Spotify recommendations on/off |
| Cache | Song cache limit (`512 MB` default; accepts `MB`/`GB`, `0` = off), metadata TTL hours, clear song/metadata caches |
| Integrations | Discord Rich Presence on/off and Discord application client ID |
| Keys | Rebind any action; press a key while the row is selected, `Esc` to cancel |

The same fields live under `theme`, `lyrics`, `ui`, `keys`, and top-level audio
keys in `config.json`. Old config files keep working: all new sections have
defaults. Example:

```json
"theme": { "name": "dracula", "accent": "#ff79c6" },
"ui": { "layout_split": 60, "mouse": true, "show_status_bar": true, "show_help_hint": true },
"keys": { "toggle_lyrics": "L", "settings": "S" },
"auto_advance": true,
"source": "auto"
```

## Rate limits (429)

- **Deezer public API**: search responses are cached in memory for the session, and HTTP 429 / `Quota limit exceeded` responses are retried with backoff. Press `r` to switch to `ytm` or `preview` if Deezer throttles your IP.
- **Deezer (public proxies)**: rustify discovers community endpoints from the Source Pool `/api/instances/deezer` feed plus built-in seeds, tries multiple proxy API shapes (`/get_url` POST, `/stream/?isrc=`, `/stream/{id}`, `/stream?i=`, `/dl/{isrc}`), verifies real audio bytes, and remembers working instances in `<config>/deezer_proxies.json`. If all proxies are down, `auto` mode falls back to YouTube Music proxies and Deezer previews.
- **YouTube Music (public proxies)**: rustify discovers instances from `api.invidious.io`, TeamPiped's public-instances list, and `jayxdcode/piped-instances`, tries up to ~25 of them per track, verifies the audio URL with a small range request, and remembers working instances in `<config>/yt_proxies.json`. If all proxies are temporarily down, `auto` mode falls back to Deezer previews.
- Run with `RUST_LOG=warn` to see which service returned the 429.

## Media keys, MPRIS & Discord Rich Presence

- **Media keys**: Play/Pause, Next, Previous (restarts if >3s in), Stop, and
  volume keys are handled directly via crossterm's `MediaKeyCode`.
- **Windows SMTC**: rustify sets the process AppUserModelID (`dxomg.rustify`)
  and registers a real **WinRT SystemMediaTransportControls** media session
  (via `ISystemMediaTransportControlsInterop` on a hidden top-level window),
  publishing title/artist/album and Play/Paused/Stopped status to Windows' Now
  Playing / media controls and receiving Play/Pause/Next/Previous/Stop button
  events. rustify does **not** grab global volume/media-key hotkeys, so system
  volume and media keys keep working normally.
- **Linux MPRIS2**: rustify registers as `org.mpris.MediaPlayer2.rustify`, so
  GNOME/KDE/system media controls and global media keys see it as a music app
  and control playback (pure-Rust `zbus`, no libdbus required). If no D-Bus
  session is available, it falls back gracefully.
- **Discord Rich Presence**: enabled by default with **no setup** — shows a
  Spotify-style "Listening to" presence (track, artist/album, remaining time)
  via Discord's local IPC socket (Windows named pipe / Unix socket), using a
  public `spotify` RPC application ID like other open-source Spotify presence
  bridges. To use your own app name/icon instead, create an application in the
  [Discord Developer Portal](https://discord.com/developers/applications) and
  set `rich_presence.discord_client_id` in `config.json` or **Settings →
  Integrations → Discord client ID**. Turn off **Discord rich presence** in the
  same tab to disable it; requires the Discord desktop client to be running.

## Caching

- **Metadata** (tracks, playlists, Liked Songs, search, radio, artists, albums)
  is cached persistently in `<config>/cache/meta.json` for `cache.meta_ttl_hours`
  (default 24 hours). If a refresh fails or you're offline, the stale cache is
  still served. Press `F` to clear the metadata cache and reload the current
  view, or use **Settings → Cache → Clear metadata cache**.
- **Songs** are cached to `<config>/cache/audio/` while they stream. Stopping
  early or switching tracks keeps the downloaded prefix (`.part` plus a format
  fingerprint sidecar); only streams read completely to EOF are committed as
  finished songs (`.audio` + `.done`).
- **Instant start from cache**: when you play a song with a cached prefix,
  rustify starts decoding from the local `.part` file immediately while a fresh
  stream URL resolves in the background. Once resolved, it verifies the format
  fingerprint matches and **seamlessly splices** decoded PCM from the live stream
  at the exact cached byte offset (appending to `.part` so the full song becomes
  cached) — no waiting on the proxy and no audible restart. If the resolved
  format differs, the stale prefix is discarded and the song streams fresh.
- **Last played / resume**: the active queue, current track, and playback
  position are saved to `<config>/last_played.json` every ~2 seconds and on
  queue change, track change, stop, or quit. On launch rustify restores the
  queue and automatically resumes that song from its saved position (finished
  songs restart from 0).
- The cache is capped by `cache.max_songs_mb` (default `512` MB; set `0` to
  disable) with least-recently-used eviction of both finished and partial files.
  Change it in **Settings → Cache → Song cache limit** (e.g. `512MB`, `1.5GB`,
  `2GB`, or `0`).

## Updates

Rustify supports two update channels, selectable in **Settings → Updates**
(`off`, `release`, `nightly`; default `nightly`), with an `auto-check on
startup` toggle and a `check / install update` action:

- **Nightly**: GitHub Actions publishes a rolling `nightly` prerelease on every
  push to `main`, with platform archives and `SHA256SUMS.txt`. The updater
  checks `/releases/tags/nightly` and verifies the archive's SHA256 against
  `SHA256SUMS.txt` before installing. Installed nightly hashes are remembered
  in `<config>/update_state.json` so the same build isn't offered twice.
- **Release (stable)**: checks `/releases/latest` for a newer version tag;
  proper `v*` releases also publish `SHA256SUMS.txt` and are verified the same
  way. If no stable release has been tagged yet, this channel simply reports no
  update (no error).

Updates are checked in the background on startup (when enabled) and on demand
(`U` or Settings → Updates → check / install update). The new binary is staged
next to the running executable; on Windows a detached helper swaps it in after
exit and relaunches rustify, so restart the app to run the new version.

## Diagnostics

rustify always writes a timestamped log to `<config>/rustify.log` (rotated to
`rustify.log.old` at 2 MB). It records startup, source/quality changes, cache
hits and partial-cache handoffs, proxy selection, HTTP/decoder timings, and
playback errors. Set `RUST_LOG=1` to also mirror logs to stderr.

## Notes

- Audio is **streamed**, not downloaded in full: `HttpStream` reads chunks on demand via HTTP, resumes dropped connections with Range requests, and keeps at most ~8 MB buffered for seeking (click/drag the progress bar uses HTTP Range). Full-length Deezer streams (from `dzmedia_url`) are `BF_CBC_STRIPE`-encrypted — `HttpStream` derives the per-track Blowfish key from the Deezer track ID and decrypts encrypted 2048-byte stripes transparently as they're read, aligning all Range requests to stripe boundaries.
- Spotify audio is never downloaded or decrypted; librespot is used only for authentication and metadata.
- Audio streams from YouTube Music proxies expire after a few hours; `rustify` resolves a fresh proxied URL right before each track plays.
- The proxy's `User-Agent`, `Referer`, and `Origin` headers are forwarded for every audio request (including HTTP Range seeks), which public Invidious `/videoplayback` endpoints require.
- If librespot's connection drops (`Connection to server closed.`), rustify
  reconnects transparently using cached credentials on the next Spotify request
  (and retries explicitly after connection errors in the TUI).
- **Streaming headroom**: a background prefetch thread keeps `stream_headroom_mb`
  (default **16 MB**, adjustable in **Settings → Audio → Stream headroom**) of
  audio buffered ahead of the playhead, so brief network drops don't interrupt
  playback. Dropped connections resume via HTTP Range with backoff.
- **Glitch-free start**: `HttpStream::open` pre-buffers ~1 MB of raw audio before
  a track starts, and a separate PCM prefetch thread decodes and analyzes audio
  (spectrum + cache writes) ahead of playback with a 1 s preroll and 3 s decoded
  cushion. The OS audio callback only pops ready PCM samples from memory, so
  decoding, decryption, network reads, or disk writes never block it.
- **Linux ALSA**: output uses an 8192-frame buffer and logs stream errors via
  `RUST_LOG=warn` instead of printing raw stderr. If the default ALSA device
  suspends or hits an xrun (`snd_pcm_avail_delay ... I/O error (5)`), rustify
  recreates the output stream and resumes from the current position. If the
  problem persists, define a stable `default` device in `~/.asoundrc` (for
  example routing through PipeWire/PulseAudio).
- Use this only for personal, local playback and respect the terms of service of the platforms involved.
