// native/tlr-launcher/src/tray.rs — Cross-platform System Tray controller (Win32 on Windows, StatusNotifierItem on Linux, NSStatusItem on macOS).

use crate::{fetch_status, format_tray_tooltip, open_browser, open_folder, TrayLaunchConfig};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ExitCode};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) fn graceful_stop_child(child: &mut Child, timeout: Duration) -> Option<i32> {
    if let Ok(Some(status)) = child.try_wait() {
        return status.code();
    }
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(b"shutdown\n");
        let _ = stdin.flush();
        drop(stdin);
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        const SIGTERM: i32 = 15;
        if let Ok(pid) = i32::try_from(child.id()) {
            if pid > 0 {
                unsafe {
                    kill(pid, SIGTERM);
                }
            }
        }
    }
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return status.code();
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = child.kill();
    child.wait().ok().and_then(|s| s.code())
}

pub(crate) const EMBEDDED_ICO: &[u8] = include_bytes!("../assets/icon.ico");

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct IcoEntry<'a> {
    pub width: u8,
    pub height: u8,
    pub bytes: &'a [u8],
}

/// Parses an `.ico` buffer and returns the directory entry matching `preferred_size` (or largest).
#[allow(dead_code)]
pub(crate) fn select_ico_entry<'a>(ico: &'a [u8], preferred_size: u8) -> Option<IcoEntry<'a>> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }
    let mut best: Option<IcoEntry<'a>> = None;
    for i in 0..count {
        let base = 6 + i * 16;
        let w = if ico[base] == 0 { 255 } else { ico[base] };
        let h = if ico[base + 1] == 0 { 255 } else { ico[base + 1] };
        let size = u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]]) as usize;
        let off = u32::from_le_bytes([ico[base + 12], ico[base + 13], ico[base + 14], ico[base + 15]]) as usize;
        if off.checked_add(size).is_none_or(|end| end > ico.len()) {
            continue;
        }
        let cand = IcoEntry {
            width: w,
            height: h,
            bytes: &ico[off..off + size],
        };
        if w == preferred_size && h == preferred_size {
            return Some(cand);
        }
        if best.as_ref().is_none_or(|b| cand.width > b.width) {
            best = Some(cand);
        }
    }
    best
}

/// Decodes a 32-bit uncompressed BGRA BMP-in-ICO image into top-down RGBA or ARGB32 pixels.
#[allow(dead_code)]
pub(crate) fn decode_ico_dib_pixels(entry_bytes: &[u8], argb_be: bool) -> Option<(u32, u32, Vec<u8>)> {
    if entry_bytes.len() < 40 {
        return None;
    }
    let header_size = u32::from_le_bytes([entry_bytes[0], entry_bytes[1], entry_bytes[2], entry_bytes[3]]) as usize;
    let width = i32::from_le_bytes([entry_bytes[4], entry_bytes[5], entry_bytes[6], entry_bytes[7]]);
    let dbl_height = i32::from_le_bytes([entry_bytes[8], entry_bytes[9], entry_bytes[10], entry_bytes[11]]);
    let bpp = u16::from_le_bytes([entry_bytes[14], entry_bytes[15]]);
    let compression = u32::from_le_bytes([entry_bytes[16], entry_bytes[17], entry_bytes[18], entry_bytes[19]]);
    if header_size < 40 || width <= 0 || dbl_height == 0 || bpp != 32 || compression != 0 {
        return None;
    }
    let w = width as usize;
    let h = (dbl_height.abs() / 2).max(1) as usize;
    let xor_len = w.checked_mul(h)?.checked_mul(4)?;
    let pixel_start = header_size;
    if entry_bytes.len() < pixel_start + xor_len {
        return None;
    }
    let pixels = &entry_bytes[pixel_start..pixel_start + xor_len];
    let bottom_up = dbl_height > 0;
    let mut out = Vec::with_capacity(xor_len);
    for row in 0..h {
        let src_row = if bottom_up { h - 1 - row } else { row };
        let row_off = src_row * w * 4;
        for col in 0..w {
            let p = row_off + col * 4;
            let b = pixels[p];
            let g = pixels[p + 1];
            let r = pixels[p + 2];
            let a = pixels[p + 3];
            if argb_be {
                out.extend_from_slice(&[a, r, g, b]);
            } else {
                out.extend_from_slice(&[r, g, b, a]);
            }
        }
    }
    Some((w as u32, h as u32, out))
}

#[derive(Clone)]
struct SharedTrayInfo {
    recordings_dir: PathBuf,
    data_dir: PathBuf,
    active_recordings: Option<u64>,
    open_url: String,
}

impl SharedTrayInfo {
    fn open_recordings_folder(&self) {
        if !open_folder(&self.recordings_dir) {
            let _ = open_folder(&self.data_dir);
        }
    }

    fn tooltip(&self) -> String {
        format_tray_tooltip(&self.open_url, self.active_recordings)
    }
}

fn spawn_status_poller(
    cfg: TrayLaunchConfig,
    shared: Arc<Mutex<SharedTrayInfo>>,
    stop_flag: Arc<std::sync::atomic::AtomicBool>,
    on_update: Box<dyn Fn() + Send>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut last_active: Option<u64> = None;
        let mut ticks = 0u32;
        while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
            if ticks == 0 {
                if let Some(st) = fetch_status(
                    &cfg.urls,
                    cfg.app_token.as_deref(),
                    std::time::Duration::from_millis(800),
                ) {
                    let mut changed = last_active != Some(st.active_recordings);
                    if let Ok(mut g) = shared.lock() {
                        if let Some(dir) = st.recordings_dir {
                            if g.recordings_dir != dir {
                                g.recordings_dir = dir;
                                changed = true;
                            }
                        }
                        if g.active_recordings != Some(st.active_recordings) {
                            g.active_recordings = Some(st.active_recordings);
                            changed = true;
                        }
                    }
                    last_active = Some(st.active_recordings);
                    if changed {
                        on_update();
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(250));
            ticks = (ticks + 1) % 20; // poll every 5s
        }
    })
}

#[cfg(target_os = "windows")]
mod win32_tray {
    use super::*;
    use std::cell::RefCell;
    use std::mem::{size_of, zeroed};
    use std::ptr::null_mut;
    use std::sync::atomic::{AtomicBool, Ordering};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreateIconFromResourceEx, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
        DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
        KillTimer, LoadIconW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
        SetTimer, TrackPopupMenu, TranslateMessage, HICON, IDI_APPLICATION, LR_DEFAULTCOLOR,
        MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, WM_APP, WM_COMMAND, WM_DESTROY,
        WM_LBUTTONDBLCLK, WM_RBUTTONUP, WM_TIMER, WNDCLASSW,
    };

    const WM_TRAY_CALLBACK: u32 = WM_APP + 1;
    const WM_TRAY_STATUS_UPDATE: u32 = WM_APP + 2;
    const TIMER_CHECK_CHILD: usize = 1;
    const CMD_OPEN_UI: usize = 1001;
    const CMD_OPEN_RECORDINGS: usize = 1002;
    const CMD_STOP_SERVER: usize = 1003;

    struct TrayState {
        child: Child,
        shared: Arc<Mutex<SharedTrayInfo>>,
        nid: NOTIFYICONDATAW,
        custom_hicon: Option<HICON>,
        exit_code: Option<i32>,
    }

    thread_local! {
        static TRAY_STATE: RefCell<Option<TrayState>> = const { RefCell::new(None) };
    }

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn write_tip(nid: &mut NOTIFYICONDATAW, tip: &str) {
        nid.szTip = [0; 128];
        for (i, u) in tip.encode_utf16().take(127).enumerate() {
            nid.szTip[i] = u;
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TIMER if wparam == TIMER_CHECK_CHILD => {
                let mut done = false;
                TRAY_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if let Ok(Some(status)) = st.child.try_wait() {
                            st.exit_code = Some(status.code().unwrap_or(0));
                            done = true;
                        }
                    }
                });
                if done {
                    PostQuitMessage(0);
                }
                0
            }
            WM_TRAY_STATUS_UPDATE => {
                TRAY_STATE.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        let tip = st
                            .shared
                            .lock()
                            .map(|g| g.tooltip())
                            .unwrap_or_else(|_| "TikTok LIVE Recorder".to_string());
                        write_tip(&mut st.nid, &tip);
                        Shell_NotifyIconW(NIM_MODIFY, &st.nid);
                    }
                });
                0
            }
            WM_TRAY_CALLBACK => {
                let ev = lparam as u32;
                if ev == WM_LBUTTONDBLCLK {
                    TRAY_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            if let Ok(g) = st.shared.lock() {
                                open_browser(&g.open_url);
                            }
                        }
                    });
                } else if ev == WM_RBUTTONUP {
                    let hmenu = CreatePopupMenu();
                    if !hmenu.is_null() {
                        let open_lbl = to_wide_null("Open UI");
                        let rec_lbl = to_wide_null("Open Recordings Folder");
                        let stop_lbl = to_wide_null("Stop Server");
                        AppendMenuW(hmenu, MF_STRING, CMD_OPEN_UI, open_lbl.as_ptr());
                        AppendMenuW(hmenu, MF_STRING, CMD_OPEN_RECORDINGS, rec_lbl.as_ptr());
                        AppendMenuW(hmenu, MF_STRING, CMD_STOP_SERVER, stop_lbl.as_ptr());
                        let mut pt: POINT = zeroed();
                        GetCursorPos(&mut pt);
                        SetForegroundWindow(hwnd);
                        TrackPopupMenu(
                            hmenu,
                            TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                            pt.x,
                            pt.y,
                            0,
                            hwnd,
                            null_mut(),
                        );
                        DestroyMenu(hmenu);
                    }
                }
                0
            }
            WM_COMMAND => {
                let cmd = wparam & 0xFFFF;
                if cmd == CMD_OPEN_UI {
                    TRAY_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            if let Ok(g) = st.shared.lock() {
                                open_browser(&g.open_url);
                            }
                        }
                    });
                } else if cmd == CMD_OPEN_RECORDINGS {
                    TRAY_STATE.with(|cell| {
                        if let Some(st) = cell.borrow().as_ref() {
                            if let Ok(g) = st.shared.lock() {
                                g.open_recordings_folder();
                            }
                        }
                    });
                } else if cmd == CMD_STOP_SERVER {
                    TRAY_STATE.with(|cell| {
                        if let Some(st) = cell.borrow_mut().as_mut() {
                            Shell_NotifyIconW(NIM_DELETE, &st.nid);
                            let code = graceful_stop_child(&mut st.child, Duration::from_secs(7))
                                .unwrap_or(0);
                            st.exit_code = Some(code);
                        }
                    });
                    PostQuitMessage(0);
                }
                0
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                0
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }

    pub fn run_with_tray(child: Child, cfg: TrayLaunchConfig) -> ExitCode {
        let shared = Arc::new(Mutex::new(SharedTrayInfo {
            recordings_dir: cfg.default_recordings_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            active_recordings: None,
            open_url: cfg.urls.open_url.clone(),
        }));

        let code = unsafe {
            let hinst = GetModuleHandleW(null_mut());
            let class_name = to_wide_null("TlrLauncherTrayWnd");
            let wc = WNDCLASSW {
                style: 0,
                lpfnWndProc: Some(wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null_mut(),
                lpszClassName: class_name.as_ptr(),
            };
            RegisterClassW(&wc);

            let title = to_wide_null("TikTok LIVE Recorder");
            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                hinst,
                null_mut(),
            );

            if hwnd.is_null() {
                let mut c = child;
                let fallback_code = c.wait().ok().and_then(|s| s.code()).unwrap_or(1);
                return ExitCode::from(fallback_code.clamp(0, 255) as u8);
            }

            let custom_hicon = select_ico_entry(EMBEDDED_ICO, 32).and_then(|entry| {
                let h = CreateIconFromResourceEx(
                    entry.bytes.as_ptr(),
                    entry.bytes.len() as u32,
                    1,
                    0x00030000,
                    32,
                    32,
                    LR_DEFAULTCOLOR,
                );
                if h.is_null() {
                    None
                } else {
                    Some(h)
                }
            });

            let mut nid: NOTIFYICONDATAW = zeroed();
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = WM_TRAY_CALLBACK;
            nid.hIcon = custom_hicon.unwrap_or_else(|| LoadIconW(null_mut(), IDI_APPLICATION));
            let initial_tip = format_tray_tooltip(&cfg.urls.open_url, None);
            write_tip(&mut nid, &initial_tip);
            Shell_NotifyIconW(NIM_ADD, &nid);
            SetTimer(hwnd, TIMER_CHECK_CHILD, 250, None);

            TRAY_STATE.with(|cell| {
                *cell.borrow_mut() = Some(TrayState {
                    child,
                    shared: Arc::clone(&shared),
                    nid,
                    custom_hicon,
                    exit_code: None,
                });
            });

            let stop_flag = Arc::new(AtomicBool::new(false));
            let hwnd_val = hwnd as usize;
            let poller = spawn_status_poller(
                cfg,
                Arc::clone(&shared),
                Arc::clone(&stop_flag),
                Box::new(move || {
                    PostMessageW(hwnd_val as HWND, WM_TRAY_STATUS_UPDATE, 0, 0);
                }),
            );

            let mut msg: MSG = zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            stop_flag.store(true, Ordering::Relaxed);
            let _ = poller.join();

            KillTimer(hwnd, TIMER_CHECK_CHILD);
            TRAY_STATE.with(|cell| {
                if let Some(mut st) = cell.borrow_mut().take() {
                    Shell_NotifyIconW(NIM_DELETE, &st.nid);
                    if let Some(h) = st.custom_hicon.take() {
                        DestroyIcon(h);
                    }
                    let final_code = st.exit_code.unwrap_or_else(|| {
                        graceful_stop_child(&mut st.child, Duration::from_secs(7)).unwrap_or(0)
                    });
                    DestroyWindow(hwnd);
                    ExitCode::from(final_code.clamp(0, 255) as u8)
                } else {
                    DestroyWindow(hwnd);
                    ExitCode::from(0)
                }
            })
        };

        code
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::*;
    use ksni::blocking::TrayMethods;
    use ksni::{menu, Icon, ToolTip, Tray};
    use std::sync::atomic::{AtomicBool, Ordering};

    struct LinuxTray {
        shared: Arc<Mutex<SharedTrayInfo>>,
        stop_requested: Arc<AtomicBool>,
        icon_pixmap: Vec<Icon>,
    }

    impl Tray for LinuxTray {
        fn id(&self) -> String {
            "tlr-launcher".to_string()
        }

        fn title(&self) -> String {
            "TikTok LIVE Recorder".to_string()
        }

        fn tool_tip(&self) -> ToolTip {
            let desc = self
                .shared
                .lock()
                .map(|g| g.tooltip())
                .unwrap_or_else(|_| "TikTok LIVE Recorder".to_string());
            ToolTip {
                title: "TikTok LIVE Recorder".to_string(),
                description: desc,
                icon_name: String::new(),
                icon_pixmap: Vec::new(),
            }
        }

        fn icon_name(&self) -> String {
            if self.icon_pixmap.is_empty() {
                "media-record".to_string()
            } else {
                String::new()
            }
        }

        fn icon_pixmap(&self) -> Vec<Icon> {
            self.icon_pixmap.clone()
        }

        fn menu(&self) -> Vec<menu::MenuItem<Self>> {
            use ksni::menu::*;
            vec![
                StandardItem {
                    label: "Open UI".to_string(),
                    activate: Box::new(|this: &mut LinuxTray| {
                        if let Ok(g) = this.shared.lock() {
                            open_browser(&g.open_url);
                        }
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: "Open Recordings Folder".to_string(),
                    activate: Box::new(|this: &mut LinuxTray| {
                        if let Ok(g) = this.shared.lock() {
                            g.open_recordings_folder();
                        }
                    }),
                    ..Default::default()
                }
                .into(),
                Separator.into(),
                StandardItem {
                    label: "Stop Server".to_string(),
                    activate: Box::new(|this: &mut LinuxTray| {
                        this.stop_requested.store(true, Ordering::Relaxed);
                    }),
                    ..Default::default()
                }
                .into(),
            ]
        }
    }

    pub fn run_with_tray(mut child: Child, cfg: TrayLaunchConfig) -> ExitCode {
        let shared = Arc::new(Mutex::new(SharedTrayInfo {
            recordings_dir: cfg.default_recordings_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            active_recordings: None,
            open_url: cfg.urls.open_url.clone(),
        }));
        let stop_requested = Arc::new(AtomicBool::new(false));
        let icon_pixmap = select_ico_entry(EMBEDDED_ICO, 32)
            .and_then(|e| decode_ico_dib_pixels(e.bytes, true))
            .map(|(w, h, data)| {
                vec![Icon {
                    width: w as i32,
                    height: h as i32,
                    data,
                }]
            })
            .unwrap_or_default();

        let tray = LinuxTray {
            shared: Arc::clone(&shared),
            stop_requested: Arc::clone(&stop_requested),
            icon_pixmap,
        };

        let Ok(handle) = tray.spawn() else {
            // Headless / no D-Bus session fallback
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(0);
            return ExitCode::from(code.clamp(0, 255) as u8);
        };

        let poller_stop = Arc::new(AtomicBool::new(false));
        let handle_for_poller = handle.clone();
        let poller = spawn_status_poller(
            cfg,
            Arc::clone(&shared),
            Arc::clone(&poller_stop),
            Box::new(move || {
                handle_for_poller.update(|_| {});
            }),
        );

        let mut exit_code = 0i32;
        loop {
            if stop_requested.load(Ordering::Relaxed) {
                exit_code = graceful_stop_child(&mut child, Duration::from_secs(7)).unwrap_or(0);
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = status.code().unwrap_or(0);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }

        poller_stop.store(true, Ordering::Relaxed);
        let _ = poller.join();
        handle.shutdown();
        ExitCode::from(exit_code.clamp(0, 255) as u8)
    }
}

#[cfg(target_os = "macos")]
mod macos_tray {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tray_icon::menu::{Menu, MenuEvent, MenuItem};
    use tray_icon::{Icon, TrayIconBuilder};

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopDefaultMode: *const c_void;
        fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source_handled: u8) -> i32;
    }

    pub fn run_with_tray(mut child: Child, cfg: TrayLaunchConfig) -> ExitCode {
        let shared = Arc::new(Mutex::new(SharedTrayInfo {
            recordings_dir: cfg.default_recordings_dir.clone(),
            data_dir: cfg.data_dir.clone(),
            active_recordings: None,
            open_url: cfg.urls.open_url.clone(),
        }));

        let menu = Menu::new();
        let open_item = MenuItem::new("Open UI", true, None);
        let folder_item = MenuItem::new("Open Recordings Folder", true, None);
        let stop_item = MenuItem::new("Stop Server", true, None);
        let _ = menu.append(&open_item);
        let _ = menu.append(&folder_item);
        let _ = menu.append(&stop_item);

        let icon = select_ico_entry(EMBEDDED_ICO, 32)
            .and_then(|e| decode_ico_dib_pixels(e.bytes, false))
            .and_then(|(w, h, rgba)| Icon::from_rgba(rgba, w, h).ok());

        let mut builder = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip(format_tray_tooltip(&cfg.urls.open_url, None));
        if let Some(ic) = icon {
            builder = builder.with_icon(ic);
        }

        let Ok(tray_icon) = builder.build() else {
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(0);
            return ExitCode::from(code.clamp(0, 255) as u8);
        };

        let needs_tip_update = Arc::new(AtomicBool::new(false));
        let tip_flag = Arc::clone(&needs_tip_update);
        let poller_stop = Arc::new(AtomicBool::new(false));
        let poller = spawn_status_poller(
            cfg,
            Arc::clone(&shared),
            Arc::clone(&poller_stop),
            Box::new(move || {
                tip_flag.store(true, Ordering::Relaxed);
            }),
        );

        let menu_rx = MenuEvent::receiver();
        let mut exit_code = 0i32;
        loop {
            unsafe {
                CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.15, 0);
            }
            if needs_tip_update.swap(false, Ordering::Relaxed) {
                if let Ok(g) = shared.lock() {
                    let _ = tray_icon.set_tooltip(Some(g.tooltip()));
                }
            }
            while let Ok(ev) = menu_rx.try_recv() {
                if ev.id == open_item.id() {
                    if let Ok(g) = shared.lock() {
                        open_browser(&g.open_url);
                    }
                } else if ev.id == folder_item.id() {
                    if let Ok(g) = shared.lock() {
                        g.open_recordings_folder();
                    }
                } else if ev.id == stop_item.id() {
                    let code = graceful_stop_child(&mut child, Duration::from_secs(7)).unwrap_or(0);
                    poller_stop.store(true, Ordering::Relaxed);
                    let _ = poller.join();
                    return ExitCode::from(code.clamp(0, 255) as u8);
                }
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_code = status.code().unwrap_or(0);
                break;
            }
        }

        poller_stop.store(true, Ordering::Relaxed);
        let _ = poller.join();
        ExitCode::from(exit_code.clamp(0, 255) as u8)
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn run_with_tray(child: Child, cfg: TrayLaunchConfig) -> ExitCode {
    win32_tray::run_with_tray(child, cfg)
}

#[cfg(target_os = "linux")]
pub(crate) fn run_with_tray(child: Child, cfg: TrayLaunchConfig) -> ExitCode {
    linux_tray::run_with_tray(child, cfg)
}

#[cfg(target_os = "macos")]
pub(crate) fn run_with_tray(child: Child, cfg: TrayLaunchConfig) -> ExitCode {
    macos_tray::run_with_tray(child, cfg)
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
pub(crate) fn run_with_tray(mut child: Child, _cfg: TrayLaunchConfig) -> ExitCode {
    match child.wait() {
        Ok(status) => ExitCode::from(status.code().unwrap_or(0).clamp(0, 255) as u8),
        Err(_) => ExitCode::from(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_embedded_ico_and_decodes_pixels() {
        let e16 = select_ico_entry(EMBEDDED_ICO, 16).expect("16x16 entry");
        assert_eq!(e16.width, 16);
        let e32 = select_ico_entry(EMBEDDED_ICO, 32).expect("32x32 entry");
        assert_eq!(e32.width, 32);
        let (w, h, rgba) = decode_ico_dib_pixels(e32.bytes, false).expect("rgba decode");
        assert_eq!((w, h), (32, 32));
        assert_eq!(rgba.len(), 32 * 32 * 4);
        let (_, _, argb) = decode_ico_dib_pixels(e32.bytes, true).expect("argb decode");
        assert_eq!(argb.len(), 32 * 32 * 4);
    }

    #[test]
    fn graceful_stop_child_handles_fast_exit_with_piped_stdin() {
        use std::process::{Command, Stdio};

        #[cfg(windows)]
        let mut child = Command::new("cmd")
            .args(["/C", "exit 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cmd");

        #[cfg(not(windows))]
        let mut child = Command::new("sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");

        let code = graceful_stop_child(&mut child, Duration::from_secs(2));
        assert_eq!(code, Some(0));
    }
}
