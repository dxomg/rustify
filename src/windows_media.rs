//! Windows OS media integration:
//! - Sets an explicit AppUserModelID so WASAPI/WASAPI sessions from this
//!   console process are attributed to rustify in the Windows volume mixer /
//!   media controls instead of an unnamed system process.
//! - Registers global hotkeys for physical media keys (Play/Pause, Next,
//!   Previous, Stop, Volume Up/Down) so they work even when a terminal owns
//!   foreground focus and doesn't forward `WM_APPCOMMAND`.

use std::{ffi::c_void, ptr};

use tokio::sync::mpsc;

use crate::mpris::MediaCommand;

const WM_HOTKEY: u32 = 0x0312;
const VK_MEDIA_NEXT_TRACK: u32 = 0xB0;
const VK_MEDIA_PREV_TRACK: u32 = 0xB1;
const VK_MEDIA_STOP: u32 = 0xB2;
const VK_MEDIA_PLAY_PAUSE: u32 = 0xB3;
const VK_VOLUME_DOWN: u32 = 0xAE;
const VK_VOLUME_UP: u32 = 0xAF;

#[repr(C)]
struct Msg {
    hwnd: *mut c_void,
    message: u32,
    w_param: usize,
    l_param: isize,
    time: u32,
    pt_x: i32,
    pt_y: i32,
}

#[link(name = "user32")]
extern "system" {
    fn RegisterHotKey(hwnd: *mut c_void, id: i32, modifiers: u32, vk: u32) -> i32;
    fn UnregisterHotKey(hwnd: *mut c_void, id: i32) -> i32;
    fn GetMessageW(msg: *mut Msg, hwnd: *mut c_void, min: u32, max: u32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn SetCurrentProcessExplicitAppUserModelID(app_id: *const u16) -> i32;
}

fn set_aumid() {
    let app_id: Vec<u16> = "dxomg.rustify\0".encode_utf16().collect();
    let hr = unsafe { SetCurrentProcessExplicitAppUserModelID(app_id.as_ptr()) };
    if hr >= 0 {
        log::info!("Windows AppUserModelID set to dxomg.rustify");
    } else {
        log::warn!("SetCurrentProcessExplicitAppUserModelID failed (HRESULT {hr:#x})");
    }
}

pub fn start(tx: mpsc::UnboundedSender<MediaCommand>) {
    set_aumid();

    std::thread::Builder::new()
        .name("win-media-keys".into())
        .spawn(move || {
            let bindings: [(i32, u32, MediaCommand); 6] = [
                (1, VK_MEDIA_PLAY_PAUSE, MediaCommand::PlayPause),
                (2, VK_MEDIA_NEXT_TRACK, MediaCommand::Next),
                (3, VK_MEDIA_PREV_TRACK, MediaCommand::Previous),
                (4, VK_MEDIA_STOP, MediaCommand::Stop),
                (5, VK_VOLUME_UP, MediaCommand::RaiseVolume),
                (6, VK_VOLUME_DOWN, MediaCommand::LowerVolume),
            ];
            let mut registered = Vec::new();
            for (id, vk, _) in &bindings {
                // HWND = NULL registers a global hotkey for this thread.
                let ok = unsafe { RegisterHotKey(ptr::null_mut(), *id, 0, *vk) != 0 };
                if ok {
                    registered.push(*id);
                } else {
                    log::warn!("Windows global media hotkey id={id} vk={vk:#x} unavailable (another app may own it)");
                }
            }
            log::info!("registered {} Windows global media hotkeys", registered.len());
            if registered.is_empty() {
                return;
            }
            let mut msg = Msg {
                hwnd: ptr::null_mut(),
                message: 0,
                w_param: 0,
                l_param: 0,
                time: 0,
                pt_x: 0,
                pt_y: 0,
            };
            loop {
                let ret = unsafe { GetMessageW(&mut msg, ptr::null_mut(), 0, 0) };
                if ret <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY {
                    if let Some((_, _, cmd)) = bindings.iter().find(|(id, _, _)| *id as usize == msg.w_param) {
                        let _ = tx.send(*cmd);
                    }
                }
            }
            for id in registered {
                unsafe { UnregisterHotKey(ptr::null_mut(), id) };
            }
        })
        .ok();
}
