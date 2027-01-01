//! Windows SMTC (System Media Transport Controls) integration.
//!
//! Creates a hidden top-level HWND owned by this process, obtains
//! `SystemMediaTransportControls` via `ISystemMediaTransportControlsInterop`
//! (the supported desktop-app path), publishes now-playing metadata, album
//! artwork and status, and receives transport button events. Does NOT grab
//! global hotkeys, so system volume/media keys keep working normally.

use std::sync::{Mutex, OnceLock};

use tokio::sync::mpsc;
use windows::{
    core::{factory, HSTRING, Ref},
    Foundation::TypedEventHandler,
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, SystemMediaTransportControls,
        SystemMediaTransportControlsButton, SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsDisplayUpdater,
    },
    Storage::Streams::{
        DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference,
    },
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::WinRT::{
            ISystemMediaTransportControlsInterop, RoInitialize, RoUninitialize,
            RO_INIT_MULTITHREADED,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, GetMessageW, RegisterClassW, MSG,
            WINDOW_EX_STYLE, WNDCLASSW, WS_POPUP,
        },
    },
};

use crate::mpris::{MediaCommand, MediaState};

const APP_ID: &str = "dxomg.rustify";

#[link(name = "shell32")]
extern "system" {
    fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
}

struct Controls {
    smtc: SystemMediaTransportControls,
    updater: SystemMediaTransportControlsDisplayUpdater,
    last_status: &'static str,
    last_title: String,
    last_artist: String,
    last_album: String,
    last_cover_url: Option<String>,
}

static CONTROLS: OnceLock<Mutex<Option<Controls>>> = OnceLock::new();
static BUTTON_TOKEN: OnceLock<Mutex<Option<i64>>> = OnceLock::new();

fn controls() -> &'static Mutex<Option<Controls>> {
    CONTROLS.get_or_init(|| Mutex::new(None))
}

fn button_token() -> &'static Mutex<Option<i64>> {
    BUTTON_TOKEN.get_or_init(|| Mutex::new(None))
}

fn set_aumid() {
    let app_id: Vec<u16> = format!("{APP_ID}\0").encode_utf16().collect();
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr()) };
    if hr >= 0 {
        log::info!("Windows AppUserModelID set to {APP_ID}");
    } else {
        log::warn!("SetCurrentProcessExplicitAppUserModelID failed (HRESULT {hr:#x})");
    }
}

unsafe extern "system" fn wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    DefWindowProcW(hwnd, msg, wparam, lparam)
}

fn smtc_command(button: SystemMediaTransportControlsButton) -> Option<MediaCommand> {
    if button == SystemMediaTransportControlsButton::Play {
        Some(MediaCommand::Play)
    } else if button == SystemMediaTransportControlsButton::Pause {
        Some(MediaCommand::Pause)
    } else if button == SystemMediaTransportControlsButton::Stop {
        Some(MediaCommand::Stop)
    } else if button == SystemMediaTransportControlsButton::Next
        || button == SystemMediaTransportControlsButton::FastForward
    {
        Some(MediaCommand::Next)
    } else if button == SystemMediaTransportControlsButton::Previous
        || button == SystemMediaTransportControlsButton::Rewind
    {
        Some(MediaCommand::Previous)
    } else {
        None
    }
}

/// Pump window messages so the hidden SMTC window stays alive.
fn message_loop() {
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !ret.as_bool() {
            break;
        }
    }
}

pub fn start(tx: mpsc::UnboundedSender<MediaCommand>) {
    set_aumid();
    let tx_events = tx;

    std::thread::Builder::new()
        .name("win-smtc".into())
        .spawn(move || {
            // SMTC requires a COM apartment on this thread.
            if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                log::warn!("WinRT RoInitialize failed: {e:?}");
                return;
            }
            let class_name: Vec<u16> = "RustifySmtcWindow\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                style: windows::Win32::UI::WindowsAndMessaging::WNDCLASS_STYLES(0),
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: HINSTANCE::default(),
                hIcon: Default::default(),
                hCursor: Default::default(),
                hbrBackground: Default::default(),
                lpszMenuName: windows::core::PCWSTR::null(),
                lpszClassName: windows::core::PCWSTR(class_name.as_ptr()),
            };
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                log::warn!("RegisterClassW failed for SMTC window");
                unsafe { RoUninitialize() };
                return;
            }
            let Ok(hwnd) = (unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    windows::core::PCWSTR(class_name.as_ptr()),
                    windows::core::PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    None,
                    None,
                )
            }) else {
                log::warn!("CreateWindowExW failed for SMTC window");
                unsafe { RoUninitialize() };
                return;
            };

            let result = (|| -> windows::core::Result<()> {
                let interop = factory::<SystemMediaTransportControls, ISystemMediaTransportControlsInterop>()?;
                let smtc: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd) }?;
                smtc.SetIsEnabled(true)?;
                smtc.SetIsPlayEnabled(true)?;
                smtc.SetIsPauseEnabled(true)?;
                smtc.SetIsStopEnabled(true)?;
                smtc.SetIsNextEnabled(true)?;
                smtc.SetIsPreviousEnabled(true)?;
                smtc.SetPlaybackStatus(MediaPlaybackStatus::Stopped)?;
                let updater = smtc.DisplayUpdater()?;
                updater.SetType(MediaPlaybackType::Music)?;
                updater.SetAppMediaId(&HSTRING::from(APP_ID))?;
                updater.Update()?;

                let button_tx = tx_events.clone();
                let token = smtc.ButtonPressed(&TypedEventHandler::new(
                    move |_, args: Ref<'_, SystemMediaTransportControlsButtonPressedEventArgs>| {
                        if let Ok(args) = args.ok() {
                            if let Ok(button) = args.Button() {
                                if let Some(cmd) = smtc_command(button) {
                                    let _ = button_tx.send(cmd);
                                }
                            }
                        }
                        Ok(())
                    },
                ))?;

                *controls().lock().unwrap() = Some(Controls {
                    smtc: smtc.clone(),
                    updater,
                    last_status: "Stopped",
                    last_title: String::new(),
                    last_artist: String::new(),
                    last_album: String::new(),
                    last_cover_url: None,
                });
                *button_token().lock().unwrap() = Some(token);
                log::info!("Windows SMTC media session registered for {APP_ID}");
                Ok(())
            })();

            if let Err(e) = result {
                log::warn!("Windows SMTC registration failed: {e:?}");
                unsafe { RoUninitialize() };
                return;
            }

            // Keep the hidden SMTC window alive and pumping messages.
            message_loop();
            unsafe { RoUninitialize() };
        })
        .ok();
}

#[cfg(test)]
#[ignore = "requires Windows SMTC and network"]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    #[ignore = "requires Windows SMTC and network"]
    fn publishes_smtc_metadata_and_artwork() {
        crate::file_log::init();
        let (tx, _rx) = mpsc::unbounded_channel();
        start(tx);
        std::thread::sleep(Duration::from_millis(400));
        update(&MediaState {
            status: "Playing",
            title: "Harder, Better, Faster, Stronger".into(),
            artist: "Daft Punk".into(),
            album: "Discovery".into(),
            cover_url: Some(
                "https://cdn-images.dzcdn.net/images/cover/5718f7c81c27e0b2417e2a4c45224f8a/1000x1000-000000-80-0-0.jpg"
                    .into(),
            ),
            ..Default::default()
        });
        std::thread::sleep(Duration::from_secs(4));
    }
}

/// Publish the current track/status to Windows SMTC.
pub fn update(state: &MediaState) {
    let mut guard = controls().lock().unwrap();
    let Some(ctrl) = guard.as_mut() else {
        return;
    };
    if ctrl.last_status == state.status
        && ctrl.last_title == state.title
        && ctrl.last_artist == state.artist
        && ctrl.last_album == state.album
    {
        return;
    }
    let status = match state.status {
        "Playing" => MediaPlaybackStatus::Playing,
        "Paused" => MediaPlaybackStatus::Paused,
        _ => MediaPlaybackStatus::Stopped,
    };
    let cover_changed = ctrl.last_cover_url != state.cover_url;
    ctrl.last_cover_url = state.cover_url.clone();
    let thumbnail_url = if state.title.is_empty() {
        None
    } else {
        state.cover_url.clone().filter(|u| cover_changed)
    };
    let smtc_for_art = ctrl.smtc.clone();

    let result = (|| -> windows::core::Result<()> {
        let updater = ctrl.updater.clone();
        updater.ClearAll()?;
        if !state.title.is_empty() {
            updater.SetType(MediaPlaybackType::Music)?;
            let props = updater.MusicProperties()?;
            props.SetTitle(&HSTRING::from(&state.title))?;
            props.SetArtist(&HSTRING::from(&state.artist))?;
            if !state.album.is_empty() {
                props.SetAlbumTitle(&HSTRING::from(&state.album))?;
            }
        }
        updater.Update()?;
        ctrl.smtc.SetPlaybackStatus(status)?;
        Ok(())
    })();
    if let Err(e) = result {
        log::warn!("Windows SMTC update failed: {e:?}");
    } else {
        ctrl.last_status = state.status;
        ctrl.last_title = state.title.clone();
        ctrl.last_artist = state.artist.clone();
        ctrl.last_album = state.album.clone();
    }
    if let Some(url) = thumbnail_url {
        spawn_thumbnail(smtc_for_art, url);
    }
}

/// Download Spotify album art (i.scdn.co) in the background and publish it as
/// the SMTC thumbnail so Windows' Now Playing UI shows the song picture.
fn spawn_thumbnail(smtc: SystemMediaTransportControls, url: String) {
    std::thread::Builder::new()
        .name("win-smtc-art".into())
        .spawn(move || {
            let Ok(client) = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(6))
                .build()
            else { return };
            let Ok(resp) = client.get(&url).send() else { return };
            let Ok(bytes) = resp.bytes() else { return };
            if bytes.is_empty() || bytes.len() > 4 * 1024 * 1024 {
                return;
            }
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            let result = (|| -> windows::core::Result<()> {
                let stream = InMemoryRandomAccessStream::new()?;
                let writer = DataWriter::CreateDataWriter(&stream)?;
                writer.WriteBytes(&bytes)?;
                writer.StoreAsync()?.get()?;
                writer.DetachStream()?;
                stream.Seek(0)?;
                let reference = RandomAccessStreamReference::CreateFromStream(&stream)?;
                let updater = smtc.DisplayUpdater()?;
                updater.SetThumbnail(&reference)?;
                updater.Update()?;
                Ok(())
            })();
            match result {
                Ok(()) => log::info!("Windows SMTC album art published"),
                Err(e) => log::warn!("Windows SMTC album art failed: {e:?}"),
            }
            unsafe { RoUninitialize() };
        })
        .ok();
}
