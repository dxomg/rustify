//! Windows SMTC (System Media Transport Controls) integration.
//!
//! Creates a hidden top-level HWND owned by this process, obtains
//! `SystemMediaTransportControls` via `ISystemMediaTransportControlsInterop`
//! (the supported desktop-app path), publishes now-playing metadata and status,
//! and receives transport button events. Also registers global media-key
//! hotkeys as a fallback for keyboards that don't route through SMTC.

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
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM},
        System::WinRT::{
            ISystemMediaTransportControlsInterop, RoInitialize, RoUninitialize,
            RO_INIT_MULTITHREADED,
        },
        UI::{
            Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS},
            WindowsAndMessaging::{
                CreateWindowExW, DefWindowProcW, GetMessageW, RegisterClassW, MSG,
                WINDOW_EX_STYLE, WNDCLASSW, WM_HOTKEY, WS_POPUP,
            },
        },
    },
};

use crate::mpris::{MediaCommand, MediaState};

const APP_ID: &str = "dxomg.rustify";
const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
const VK_MEDIA_STOP: u32 = 0xB2;
const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;
const VK_VOLUME_DOWN: u32 = 0xAE;
const VK_VOLUME_UP: u32 = 0xAF;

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

fn register_hotkeys(tx: mpsc::UnboundedSender<MediaCommand>, include_media: bool) {
    let mut bindings: Vec<(i32, u32, MediaCommand)> = vec![
        (5, VK_VOLUME_UP, MediaCommand::RaiseVolume),
        (6, VK_VOLUME_DOWN, MediaCommand::LowerVolume),
    ];
    if include_media {
        bindings.extend([
            (1, VK_MEDIA_PLAY_PAUSE, MediaCommand::PlayPause),
            (2, VK_MEDIA_NEXT_TRACK, MediaCommand::Next),
            (3, VK_MEDIA_PREV_TRACK, MediaCommand::Previous),
            (4, VK_MEDIA_STOP, MediaCommand::Stop),
        ]);
    }
    let mut registered = Vec::new();
    for (id, vk, _) in &bindings {
        if unsafe { RegisterHotKey(None, *id, HOT_KEY_MODIFIERS(0), *vk) }.is_ok() {
            registered.push(*id);
        } else {
            log::debug!("Windows global hotkey id={id} vk={vk:#x} unavailable");
        }
    }
    log::info!("registered {} Windows global hotkeys", registered.len());
    let mut msg = MSG::default();
    loop {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if !ret.as_bool() {
            break;
        }
        if msg.message == WM_HOTKEY {
            if let Some((_, _, cmd)) = bindings.iter().find(|(id, _, _)| *id as usize == msg.wParam.0) {
                let _ = tx.send(*cmd);
            }
        }
    }
    for id in registered {
        let _ = unsafe { UnregisterHotKey(None, id) };
    }
}

pub fn start(tx: mpsc::UnboundedSender<MediaCommand>) {
    set_aumid();
    let tx_events = tx.clone();

    std::thread::Builder::new()
        .name("win-smtc".into())
        .spawn(move || {
            // SMTC requires a COM apartment on this thread.
            if let Err(e) = unsafe { RoInitialize(RO_INIT_MULTITHREADED) } {
                log::warn!("WinRT RoInitialize failed: {e:?}");
                register_hotkeys(tx.clone(), true);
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
                register_hotkeys(tx, true);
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
                register_hotkeys(tx, true);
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
                });
                *button_token().lock().unwrap() = Some(token);
                log::info!("Windows SMTC media session registered for {APP_ID}");
                Ok(())
            })();

            if let Err(e) = result {
                log::warn!("Windows SMTC registration failed: {e:?}; falling back to global hotkeys");
                register_hotkeys(tx, true);
                unsafe { RoUninitialize() };
                return;
            }

            // Volume keys are not delivered via SMTC ButtonPressed.
            register_hotkeys(tx, false);
            unsafe { RoUninitialize() };
        })
        .ok();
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
}
