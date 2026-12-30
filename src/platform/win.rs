//! Win32 glue: global hotkeys, tray icon, screen capture, region selector,
//! clipboard text grabbing, DPAPI secrets and the autostart entry.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use image::RgbaImage;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{DwmFlush, DwmSetWindowAttribute, DWMWA_TRANSITIONS_FORCEDISABLED};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::Security::Cryptography::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Controls::Dialogs::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{Capture, HotkeyEvent, HotkeyKind, PlatformEvent};
use crate::logging;
use crate::shortcuts::{format_shortcut, Shortcut};

type Callback = Arc<dyn Fn(PlatformEvent) + Send + Sync>;

static CALLBACK: OnceLock<Callback> = OnceLock::new();
static PLATFORM_THREAD_ID: AtomicU32 = AtomicU32::new(0);

pub fn dispatch(ev: PlatformEvent) {
    if let Some(cb) = CALLBACK.get() {
        cb(ev);
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn mouse_lparam(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

// ---------------------------------------------------------------------------
// Foreground window helpers
// ---------------------------------------------------------------------------

pub fn foreground_hwnd() -> isize {
    unsafe { GetForegroundWindow() as isize }
}

/// Executable stem of the process owning `hwnd`, e.g. "notepad".
pub fn app_name_for_hwnd(hwnd: isize) -> Option<String> {
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd as HWND, &mut pid);
        if pid == 0 {
            return None;
        }
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(process);
        if ok == 0 {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        let file = path.rsplit(['\\', '/']).next().unwrap_or(&path);
        let stem = file.strip_suffix(".exe").unwrap_or(file);
        if stem.is_empty() { None } else { Some(stem.to_string()) }
    }
}

pub fn title_for_hwnd(hwnd: isize) -> Option<String> {
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let mut buf = [0u16; 512];
        let len = GetWindowTextW(hwnd as HWND, buf.as_mut_ptr(), buf.len() as i32);
        if len <= 0 {
            return None;
        }
        Some(String::from_utf16_lossy(&buf[..len as usize]))
    }
}

// ---------------------------------------------------------------------------
// Screen capture
// ---------------------------------------------------------------------------

/// Capture a rectangle of the primary/virtual desktop into an RGBA image.
pub fn capture_rect(x: i32, y: i32, w: i32, h: i32) -> Result<RgbaImage, String> {
    if w <= 0 || h <= 0 {
        return Err("empty capture rectangle".into());
    }
    if w as u64 * h as u64 > 60_000_000 {
        return Err("capture too large".into());
    }
    unsafe {
        let screen_dc = GetDC(null_mut());
        if screen_dc.is_null() {
            return Err("could not get the screen device context".into());
        }
        let mem_dc = CreateCompatibleDC(screen_dc);
        let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
        if mem_dc.is_null() || bitmap.is_null() {
            if !bitmap.is_null() {
                DeleteObject(bitmap as HGDIOBJ);
            }
            if !mem_dc.is_null() {
                DeleteDC(mem_dc);
            }
            ReleaseDC(null_mut(), screen_dc);
            return Err("could not allocate the capture bitmap".into());
        }
        let old = SelectObject(mem_dc, bitmap as HGDIOBJ);
        let copied = BitBlt(mem_dc, 0, 0, w, h, screen_dc, x, y, SRCCOPY | CAPTUREBLT);

        let mut pixels = vec![0u8; (w as usize) * (h as usize) * 4];
        let mut ok = copied != 0;
        if ok {
            let mut bmi: BITMAPINFO = std::mem::zeroed();
            bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
            bmi.bmiHeader.biWidth = w;
            bmi.bmiHeader.biHeight = -h; // top-down rows
            bmi.bmiHeader.biPlanes = 1;
            bmi.bmiHeader.biBitCount = 32;
            bmi.bmiHeader.biCompression = BI_RGB;
            let lines = GetDIBits(
                mem_dc,
                bitmap,
                0,
                h as u32,
                pixels.as_mut_ptr() as *mut c_void,
                &mut bmi,
                DIB_RGB_COLORS,
            );
            ok = lines != 0;
        }
        SelectObject(mem_dc, old);
        DeleteObject(bitmap as HGDIOBJ);
        DeleteDC(mem_dc);
        ReleaseDC(null_mut(), screen_dc);

        if !ok {
            return Err("screen capture failed".into());
        }
        // BGRA -> RGBA, and make every pixel opaque.
        for px in pixels.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        RgbaImage::from_raw(w as u32, h as u32, pixels)
            .ok_or_else(|| "capture buffer was the wrong size".to_string())
    }
}

fn clamp_to_virtual_screen(x: i32, y: i32, w: i32, h: i32) -> (i32, i32, i32, i32) {
    unsafe {
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let left = x.max(vx);
        let top = y.max(vy);
        let right = (x + w).min(vx + vw);
        let bottom = (y + h).min(vy + vh);
        (left, top, (right - left).max(0), (bottom - top).max(0))
    }
}

/// Capture the previously focused window's on-screen rectangle.
pub fn capture_window(hwnd: isize) -> Option<Capture> {
    if hwnd == 0 {
        return None;
    }
    unsafe {
        let h = hwnd as HWND;
        if IsWindowVisible(h) == 0 || IsIconic(h) != 0 {
            return None;
        }
        let mut rect: RECT = std::mem::zeroed();
        if GetWindowRect(h, &mut rect) == 0 {
            return None;
        }
        let (x, y, w, hgt) = clamp_to_virtual_screen(
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
        );
        if w < 8 || hgt < 8 {
            return None;
        }
        let image = capture_rect(x, y, w, hgt).ok()?;
        let app = app_name_for_hwnd(hwnd);
        let title = title_for_hwnd(hwnd);
        let label = match (&app, &title) {
            (Some(a), Some(t)) if !t.is_empty() => format!("{a} — {t} · {w}×{hgt}"),
            (Some(a), _) => format!("{a} · {w}×{hgt}"),
            (None, Some(t)) if !t.is_empty() => format!("{t} · {w}×{hgt}"),
            _ => format!("Active window · {w}×{hgt}"),
        };
        Some(Capture { image, label })
    }
}

/// Capture the monitor under the mouse cursor.
pub fn capture_monitor_at_cursor() -> Option<Capture> {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            return None;
        }
        let r = info.rcMonitor;
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        let image = capture_rect(r.left, r.top, w, h).ok()?;
        Some(Capture {
            image,
            label: format!("Monitor · {w}×{h}"),
        })
    }
}

// ---------------------------------------------------------------------------
// Selected text via clipboard (best effort)
// ---------------------------------------------------------------------------

fn send_ctrl_c() {
    unsafe {
        let mut inputs: [INPUT; 4] = std::mem::zeroed();
        let defs = [
            (VK_CONTROL as u16, 0u32),
            (VK_C as u16, 0),
            (VK_C as u16, KEYEVENTF_KEYUP),
            (VK_CONTROL as u16, KEYEVENTF_KEYUP),
        ];
        for (i, (vk, flags)) in defs.iter().enumerate() {
            inputs[i].r#type = INPUT_KEYBOARD;
            inputs[i].Anonymous.ki = KEYBDINPUT {
                wVk: *vk as VIRTUAL_KEY,
                wScan: 0,
                dwFlags: *flags,
                time: 0,
                dwExtraInfo: 0,
            };
        }
        SendInput(4, inputs.as_ptr(), size_of::<INPUT>() as i32);
    }
}

/// Ask the foreground application to copy its selection (Ctrl+C), read the new
/// clipboard text, then restore the previous clipboard text.
pub fn capture_selected_text() -> Option<String> {
    let mut cb = arboard::Clipboard::new().ok()?;
    let before = cb.get_text().ok();
    send_ctrl_c();
    let mut found: Option<String> = None;
    for _ in 0..30 {
        std::thread::sleep(Duration::from_millis(15));
        if let Ok(text) = cb.get_text() {
            let changed = before.as_deref() != Some(text.as_str());
            if changed && !text.trim().is_empty() {
                found = Some(text);
                break;
            }
        }
    }
    // Put the user's clipboard back the way it was.
    if let Some(old) = before {
        let _ = cb.set_text(old);
    } else {
        let _ = cb.clear();
    }
    found
}

// ---------------------------------------------------------------------------
// Typing into another window's focused text box
// ---------------------------------------------------------------------------

fn key_input(vk: u16, scan: u16, flags: u32) -> INPUT {
    let mut inp: INPUT = unsafe { std::mem::zeroed() };
    inp.r#type = INPUT_KEYBOARD;
    inp.Anonymous.ki = KEYBDINPUT {
        wVk: vk as VIRTUAL_KEY,
        wScan: scan,
        dwFlags: flags,
        time: 0,
        dwExtraInfo: 0,
    };
    inp
}

fn send_inputs(inputs: &[INPUT]) -> Result<(), String> {
    for attempt in 0..20 {
        let sent = unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), size_of::<INPUT>() as i32) };
        if sent as usize == inputs.len() {
            return Ok(());
        }
        if sent == 0 {
            std::thread::sleep(Duration::from_millis(8));
            continue;
        }
        // Part of the batch went in: retrying would duplicate those keys.
        return Err(format!(
            "Windows accepted only {sent} of {} keyboard events (attempt {attempt})",
            inputs.len()
        ));
    }
    Err("Windows rejected the keyboard input (the input queue stayed busy)".into())
}

/// Press and release a key with a short hold time.
fn press_key(vk: u16) -> Result<(), String> {
    send_inputs(&[key_input(vk, 0, 0)])?;
    std::thread::sleep(Duration::from_millis(18));
    send_inputs(&[key_input(vk, 0, KEYEVENTF_KEYUP)])
}

/// Ctrl + <vk> (used for select-all).
fn press_ctrl_combo(vk: u16) -> Result<(), String> {
    let ctrl = VK_CONTROL as u16;
    send_inputs(&[key_input(ctrl, 0, 0), key_input(vk, 0, 0)])?;
    std::thread::sleep(Duration::from_millis(25));
    // Always release both, even if the key-up report looks odd.
    let up = [key_input(vk, 0, KEYEVENTF_KEYUP), key_input(ctrl, 0, KEYEVENTF_KEYUP)];
    let _ = send_inputs(&up);
    Ok(())
}

/// Type one batch of UTF-16 code units as Unicode keyboard input.
fn type_unicode_units(units: &[u16]) -> Result<(), String> {
    if units.is_empty() {
        return Ok(());
    }
    let mut inputs: Vec<INPUT> = Vec::with_capacity(units.len() * 2);
    for &u in units {
        inputs.push(key_input(0, u, KEYEVENTF_UNICODE));
        inputs.push(key_input(0, u, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP));
    }
    send_inputs(&inputs)
}

/// Activate a foreign window (and let Windows restore its last-focused
/// control). Only call while Saccade's process owns the foreground, because
/// Windows refuses SetForegroundWindow from a background process.
fn activate_foreign_window(target: HWND) -> bool {
    unsafe {
        if GetForegroundWindow() == target {
            return true;
        }
        if IsIconic(target) != 0 {
            ShowWindow(target, SW_RESTORE);
        }
        SetForegroundWindow(target);
        for _ in 0..10 {
            if GetForegroundWindow() == target {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // Attach to the current foreground thread so the window manager lets
        // us change the foreground window.
        let fg = GetForegroundWindow();
        let fg_tid = if fg.is_null() { 0 } else { GetWindowThreadProcessId(fg, null_mut()) };
        let cur_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
        BringWindowToTop(target);
        SetForegroundWindow(target);
        if attached {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
        for _ in 0..40 {
            if GetForegroundWindow() == target {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

/// Type `text` into the text box the user selected. `hwnd` is the foreign
/// window the user was in (0 = use the current foreign foreground window).
/// Saccade's own window is hidden while typing; the caller brings it back.
///
/// The window's last-focused control regains focus when its window is
/// activated again, so whatever text box the user clicked keeps the caret.
/// `replace` selects all first, `submit` presses Enter afterwards.
pub fn type_text_into_foreign_window(
    hwnd: isize,
    text: &str,
    replace: bool,
    submit: bool,
) -> Result<String, String> {
    let own = find_own_window();
    let mut target = hwnd as HWND;
    if target.is_null() || (!own.is_null() && target == own) || is_own_window(target as isize) {
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() || (!own.is_null() && fg == own) || is_own_window(fg as isize) {
            return Err("no target window: click into the text box you want filled first, then ask again".into());
        }
        target = fg;
    }

    // Focus the target while this process still holds the foreground, then
    // get Saccade's window out of the way.
    if !activate_foreign_window(target) {
        return Err("the selected window could not be activated, so nothing was typed".into());
    }
    hide_own_window_now();
    let mut foreground = false;
    for _ in 0..60 {
        if unsafe { GetForegroundWindow() } == target {
            foreground = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    if !foreground {
        if !activate_foreign_window(target) {
            return Err("the selected window did not come to the front, so nothing was typed".into());
        }
    }
    // Let the remapped focus settle on the text box.
    std::thread::sleep(Duration::from_millis(70));

    if replace {
        press_ctrl_combo(VK_A as u16)?;
        std::thread::sleep(Duration::from_millis(40));
    }

    // Normalize line endings, then type in small batches so a long passage
    // cannot overflow the input queue.
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut buf: Vec<u16> = Vec::with_capacity(64);
    let mut typed_chars = 0usize;
    for ch in normalized.chars() {
        let mut tmp = [0u16; 2];
        let units = ch.encode_utf16(&mut tmp);
        if buf.len() + units.len() > 48 {
            type_unicode_units(&buf)?;
            buf.clear();
            std::thread::sleep(Duration::from_millis(4));
        }
        buf.extend_from_slice(units);
        typed_chars += 1;
    }
    type_unicode_units(&buf)?;

    if submit {
        std::thread::sleep(Duration::from_millis(40));
        press_key(VK_RETURN as u16)?;
    }

    let app = app_name_for_hwnd(target as isize).unwrap_or_else(|| "the selected window".to_string());
    let mut how = String::new();
    if replace {
        how.push_str(", replacing existing text");
    }
    if submit {
        how.push_str(", then pressed Enter");
    }
    Ok(format!(
        "Typed {typed_chars} character{} into {app}{how}.",
        if typed_chars == 1 { "" } else { "s" }
    ))
}

// ---------------------------------------------------------------------------
// Region selector overlay
// ---------------------------------------------------------------------------

#[derive(Default)]
struct OverlayState {
    origin: Option<(i32, i32)>,
    current: (i32, i32),
    /// Screen-space result (x, y, w, h).
    rect: Option<(i32, i32, i32, i32)>,
}

static OVERLAY: OnceLock<Mutex<OverlayState>> = OnceLock::new();

fn overlay_state() -> &'static Mutex<OverlayState> {
    OVERLAY.get_or_init(|| Mutex::new(OverlayState::default()))
}

unsafe fn paint_overlay(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = std::mem::zeroed();
    let hdc = BeginPaint(hwnd, &mut ps);
    let mut client: RECT = std::mem::zeroed();
    GetClientRect(hwnd, &mut client);
    let black = CreateSolidBrush(0x000A0A0A);
    FillRect(hdc, &client, black);
    DeleteObject(black as HGDIOBJ);
    let st = overlay_state().lock().unwrap();
    if let Some((ox, oy)) = st.origin {
        let x1 = ox.min(st.current.0);
        let y1 = oy.min(st.current.1);
        let x2 = ox.max(st.current.0);
        let y2 = oy.max(st.current.1);
        if x2 > x1 && y2 > y1 {
            let sel = RECT { left: x1, top: y1, right: x2, bottom: y2 };
            let fill = CreateSolidBrush(0x005B4632);
            FillRect(hdc, &sel, fill);
            DeleteObject(fill as HGDIOBJ);
            let frame = CreateSolidBrush(0x00FFFFFF);
            FrameRect(hdc, &sel, frame);
            DeleteObject(frame as HGDIOBJ);
        }
    }
    drop(st);
    EndPaint(hwnd, &ps);
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_LBUTTONDOWN => {
            let (x, y) = mouse_lparam(lparam);
            let mut pt = POINT { x, y };
            unsafe { ClientToScreen(hwnd, &mut pt) };
            let mut st = overlay_state().lock().unwrap();
            st.origin = Some((pt.x, pt.y));
            st.current = (pt.x, pt.y);
            st.rect = None;
            drop(st);
            SetCapture(hwnd);
            InvalidateRect(hwnd, null_mut(), 1);
            0
        }
        WM_MOUSEMOVE => {
            let mut st = overlay_state().lock().unwrap();
            if let Some((ox, oy)) = st.origin {
                let (cx, cy) = mouse_lparam(lparam);
                let mut pt = POINT { x: cx, y: cy };
                ClientToScreen(hwnd, &mut pt);
                // Keep coordinates in screen space; origin was screen space too.
                let dx = pt.x - ox;
                let dy = pt.y - oy;
                let _ = (dx, dy);
                st.current = (pt.x, pt.y);
                drop(st);
                InvalidateRect(hwnd, null_mut(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let mut st = overlay_state().lock().unwrap();
            if let Some((ox, oy)) = st.origin {
                let (cx, cy) = mouse_lparam(lparam);
                let mut pt = POINT { x: cx, y: cy };
                ClientToScreen(hwnd, &mut pt);
                let x1 = ox.min(pt.x);
                let y1 = oy.min(pt.y);
                let w = (pt.x - ox).abs();
                let h = (pt.y - oy).abs();
                st.current = (pt.x, pt.y);
                if w >= 4 && h >= 4 {
                    st.rect = Some((x1, y1, w, h));
                }
                drop(st);
                ReleaseCapture();
                DestroyWindow(hwnd);
            }
            0
        }
        WM_KEYDOWN => {
            if wparam as u32 == VK_ESCAPE as u32 {
                let mut st = overlay_state().lock().unwrap();
                st.rect = None;
                drop(st);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_PAINT => {
            paint_overlay(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Show a full-virtual-screen selection overlay on its own thread and report the
/// chosen region (or None if cancelled) through the platform callback.
pub fn spawn_region_selector() {
    std::thread::spawn(|| {
        {
            let mut st = overlay_state().lock().unwrap();
            st.origin = None;
            st.rect = None;
        }
        unsafe {
            let hinst = GetModuleHandleW(null_mut());
            let class = wide("SaccadeRegionOverlay");
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: 0,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinst,
                hIcon: null_mut(),
                hCursor: LoadCursorW(null_mut(), IDC_CROSS),
                hbrBackground: null_mut(),
                lpszMenuName: null_mut(),
                lpszClassName: class.as_ptr(),
                hIconSm: null_mut(),
            };
            RegisterClassExW(&wc);

            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED,
                class.as_ptr(),
                wide("Saccade — select a region").as_ptr(),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                null_mut(),
                null_mut(),
                hinst,
                null_mut(),
            );
            if hwnd.is_null() {
                dispatch(PlatformEvent::RegionResult(None));
                return;
            }
            SetLayeredWindowAttributes(hwnd, 0, 120, LWA_ALPHA);
            forbid_transitions(hwnd);
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
            UpdateWindow(hwnd);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let rect = overlay_state().lock().unwrap().rect;
            match rect {
                Some((x, y, w, h)) => {
                    // The selector overlay has just been destroyed; wait for the
                    // composed desktop to stop changing before reading the region.
                    settle_after_hide(x, y, w, h);
                    match capture_rect(x, y, w, h) {
                        Ok(image) => dispatch(PlatformEvent::RegionResult(Some(Capture {
                            image,
                            label: format!("Region · {w}×{h}"),
                        }))),
                        Err(e) => {
                            dispatch(PlatformEvent::Notice(format!("Region capture failed: {e}")));
                            dispatch(PlatformEvent::RegionResult(None));
                        }
                    }
                }
                None => dispatch(PlatformEvent::RegionResult(None)),
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Hotkey + tray thread
// ---------------------------------------------------------------------------

/// Build the tray HICON from the Saccade brand mark. Returns null on failure so
/// the caller can fall back to the stock application icon.
unsafe fn brand_tray_icon() -> HICON {
    let size = 32u32;
    let rgba = crate::brand::icon_rgba(size);
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = size as i32;
    bmi.bmiHeader.biHeight = -(size as i32); // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let mut bits: *mut c_void = null_mut();
    let color = CreateDIBSection(
        null_mut(),
        &bmi,
        DIB_RGB_COLORS,
        &mut bits,
        null_mut(),
        0,
    );
    if color.is_null() || bits.is_null() {
        return null_mut();
    }
    let px_count = (size as usize) * (size as usize);
    let dst = std::slice::from_raw_parts_mut(bits as *mut u8, px_count * 4);
    for (i, px) in rgba.chunks_exact(4).enumerate() {
        let a = px[3] as u32;
        // 32bpp DIB icon pixels are BGRA with premultiplied alpha.
        dst[i * 4] = (px[2] as u32 * a / 255) as u8;
        dst[i * 4 + 1] = (px[1] as u32 * a / 255) as u8;
        dst[i * 4 + 2] = (px[0] as u32 * a / 255) as u8;
        dst[i * 4 + 3] = a as u8;
    }
    // AND mask: 1 = transparent; rows of a 1bpp bitmap are 2-byte aligned.
    let row_bytes = ((size as usize).div_ceil(16)) * 2;
    let mut mask_bits = vec![0u8; row_bytes * size as usize];
    for y in 0..size as usize {
        for x in 0..size as usize {
            if rgba[(y * size as usize + x) * 4 + 3] < 128 {
                mask_bits[y * row_bytes + x / 8] |= 1 << (7 - (x % 8));
            }
        }
    }
    let mask = CreateBitmap(
        size as i32,
        size as i32,
        1,
        1,
        mask_bits.as_ptr() as *const c_void,
    );
    if mask.is_null() {
        DeleteObject(color as HGDIOBJ);
        return null_mut();
    }
    let info = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color,
    };
    let icon = CreateIconIndirect(&info);
    DeleteObject(mask as HGDIOBJ);
    DeleteObject(color as HGDIOBJ);
    icon
}

const TRAY_CALLBACK_MSG: u32 = WM_APP + 1;
const HOTKEY_RETRY_TIMER: usize = 1;
const HOTKEY_MAX_ATTEMPTS: u32 = 10;
static HOTKEY_RETRIES: Mutex<Vec<(HotkeyKind, Shortcut, u32)>> = Mutex::new(Vec::new());

fn hotkey_id(kind: HotkeyKind) -> i32 {
    match kind {
        HotkeyKind::Open => 1,
        HotkeyKind::Screenshot => 2,
        HotkeyKind::Region => 3,
        HotkeyKind::SelectText => 4,
        HotkeyKind::Solve => 5,
    }
}

fn kind_from_id(id: i32) -> Option<HotkeyKind> {
    match id {
        1 => Some(HotkeyKind::Open),
        2 => Some(HotkeyKind::Screenshot),
        3 => Some(HotkeyKind::Region),
        4 => Some(HotkeyKind::SelectText),
        5 => Some(HotkeyKind::Solve),
        _ => None,
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return;
    }
    let show = wide("Show Saccade");
    let settings = wide("Settings…");
    let quit = wide("Quit Saccade");
    AppendMenuW(menu, MF_STRING, 1, show.as_ptr());
    AppendMenuW(menu, MF_STRING, 2, settings.as_ptr());
    AppendMenuW(menu, MF_STRING, 3, quit.as_ptr());
    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON,
        pt.x,
        pt.y,
        0,
        hwnd,
        null_mut(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match (cmd as u32) & 0xFFFF {
        1 => dispatch(PlatformEvent::TrayShow),
        2 => dispatch(PlatformEvent::TraySettings),
        3 => {
            dispatch(PlatformEvent::TrayQuit);
            PostQuitMessage(0);
        }
        _ => {}
    }
}

unsafe extern "system" fn hotkey_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY => {
            let Some(kind) = kind_from_id(wparam as i32) else {
                return 0;
            };
            let at = Instant::now();
            let prev = GetForegroundWindow();
            let prev_app = if prev.is_null() {
                None
            } else {
                app_name_for_hwnd(prev as isize)
            };
            dispatch(PlatformEvent::Hotkey(HotkeyEvent {
                kind,
                at,
                prev_hwnd: prev as isize,
                prev_app,
            }));
            match kind {
                HotkeyKind::Open => {
                    // Restore/raise from this thread immediately. When the app
                    // window is minimized the UI thread may not be frame-
                    // rendering, so waiting for the next frame can leave it
                    // minimized (and the hotkey looks like it did nothing).
                    if !bring_own_window_to_front() {
                        logging::warn("hotkey fired but Saccade's window could not be raised");
                    }
                }
                HotkeyKind::Region => spawn_region_selector(),
                HotkeyKind::SelectText => {
                    std::thread::spawn(|| {
                        let text = capture_selected_text();
                        dispatch(PlatformEvent::SelectedText(text));
                    });
                }
                _ => {}
            }
            0
        }
        WM_TIMER if wparam == HOTKEY_RETRY_TIMER => {
            let mut list = HOTKEY_RETRIES.lock().unwrap_or_else(|e| e.into_inner());
            list.retain_mut(|entry| {
                let (kind, sc, attempts) = entry;
                let ok = RegisterHotKey(
                    hwnd,
                    hotkey_id(*kind),
                    sc.modifiers() | MOD_NOREPEAT,
                    sc.vk,
                );
                if ok != 0 {
                    logging::info(&format!(
                        "global shortcut {} registered after retry",
                        format_shortcut(sc)
                    ));
                    return false;
                }
                *attempts += 1;
                if *attempts >= HOTKEY_MAX_ATTEMPTS {
                    dispatch(PlatformEvent::Notice(format!(
                        "Global shortcut {} is already in use by another application. Change it in Settings.",
                        format_shortcut(sc)
                    )));
                    return false;
                }
                true
            });
            if list.is_empty() {
                KillTimer(hwnd, HOTKEY_RETRY_TIMER);
            }
            0
        }
        TRAY_CALLBACK_MSG => {
            match (lparam as u32) & 0xFFFF {
                WM_LBUTTONUP => dispatch(PlatformEvent::TrayShow),
                WM_RBUTTONUP => show_tray_menu(hwnd),
                _ => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Start the hidden message window that owns the global hotkeys and the tray icon.
/// `callback` receives every platform event. Conflicts are reported via `Notice`.
pub fn spawn_platform_thread(
    shortcuts: Vec<(HotkeyKind, Shortcut)>,
    tray_enabled: bool,
    callback: impl Fn(PlatformEvent) + Send + Sync + 'static,
) -> Result<(), String> {
    let cb: Callback = Arc::new(callback);
    if CALLBACK.set(cb).is_err() {
        return Err("platform thread already started".into());
    }
    let tid_holder = std::thread::spawn(move || unsafe {
        let tid = GetCurrentThreadId();
        PLATFORM_THREAD_ID.store(tid, Ordering::SeqCst);
        let hinst = GetModuleHandleW(null_mut());
        let class = wide("SaccadeHotkeyWindow");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: 0,
            lpfnWndProc: Some(hotkey_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: null_mut(),
            hCursor: null_mut(),
            hbrBackground: null_mut(),
            lpszMenuName: null_mut(),
            lpszClassName: class.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("Saccade Hidden Window").as_ptr(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            hinst,
            null_mut(),
        );
        if hwnd.is_null() {
            dispatch(PlatformEvent::Notice(
                "Could not create the hotkey window; global shortcuts are unavailable.".into(),
            ));
            return;
        }

        let mut retries: Vec<(HotkeyKind, Shortcut, u32)> = Vec::new();
        for (kind, sc) in &shortcuts {
            let ok = RegisterHotKey(
                hwnd,
                hotkey_id(*kind),
                sc.modifiers() | MOD_NOREPEAT,
                sc.vk,
            );
            if ok == 0 {
                // Another process (or a previous instance still exiting at
                // sign-in) may hold the combination briefly: retry a few times
                // before reporting a conflict.
                logging::warn(&format!(
                    "global shortcut {} busy at startup; retrying",
                    format_shortcut(sc)
                ));
                retries.push((*kind, *sc, 0));
            }
        }
        if !retries.is_empty() {
            *HOTKEY_RETRIES.lock().unwrap_or_else(|e| e.into_inner()) = retries;
            SetTimer(hwnd, HOTKEY_RETRY_TIMER, 2000, None);
        }

        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        let mut tray_added = false;
        let brand_icon = if tray_enabled { brand_tray_icon() } else { null_mut() };
        if tray_enabled {
            nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
            nid.hWnd = hwnd;
            nid.uID = 1;
            nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
            nid.uCallbackMessage = TRAY_CALLBACK_MSG;
            nid.hIcon = if brand_icon.is_null() {
                LoadIconW(null_mut(), IDI_APPLICATION)
            } else {
                brand_icon
            };
            let tip: Vec<u16> = "Saccade — Alt+Q to open".encode_utf16().collect();
            for (i, ch) in tip.iter().take(127).enumerate() {
                nid.szTip[i] = *ch;
            }
            tray_added = Shell_NotifyIconW(NIM_ADD, &nid) != 0;
        }

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        if tray_added {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        if !brand_icon.is_null() {
            DestroyIcon(brand_icon);
        }
    });
    // Give the thread a moment to register before returning, but never block long.
    let _ = tid_holder;
    for _ in 0..50 {
        if PLATFORM_THREAD_ID.load(Ordering::SeqCst) != 0 {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

/// Ask the platform thread to exit (used on app quit).
pub fn request_platform_exit() {
    let tid = PLATFORM_THREAD_ID.load(Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
}

// ---------------------------------------------------------------------------
// Shell, autostart, DPAPI
// ---------------------------------------------------------------------------

pub fn shell_open(target: &str) -> Result<(), String> {
    unsafe {
        let op = wide("open");
        let file = wide(target);
        let result = ShellExecuteW(null_mut(), op.as_ptr(), file.as_ptr(), null_mut(), null_mut(), SW_SHOWNORMAL);
        if result as isize > 32 {
            Ok(())
        } else {
            Err(format!("Windows could not open `{target}` (code {})", result as isize))
        }
    }
}

/// Create or remove the per-user Run registry entry.
pub fn set_autostart(enabled: bool) -> Result<(), String> {
    unsafe {
        let sub = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
        let mut key: HKEY = null_mut();
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            null_mut(),
            0,
            KEY_SET_VALUE,
            null_mut(),
            &mut key,
            null_mut(),
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("could not open the Run registry key (error {rc})"));
        }
        let value_name = wide("Saccade");
        let result = if enabled {
            let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
            // `--hidden` keeps the login start in the tray until a hotkey opens it.
            let quoted = format!("\"{}\" --hidden", exe.display());
            let value = wide(&quoted);
            RegSetValueExW(
                key,
                value_name.as_ptr(),
                0,
                REG_SZ,
                value.as_ptr() as *const u8,
                (value.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(key, value_name.as_ptr())
        };
        RegCloseKey(key);
        // Deleting a value that is not there is fine.
        if result == ERROR_SUCCESS || (!enabled && result == 2) {
            Ok(())
        } else {
            Err(format!("registry update failed (error {result})"))
        }
    }
}

pub fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        let ok = CryptProtectData(
            &input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err("DPAPI encryption failed".into());
        }
        let bytes = if output.cbData > 0 && !output.pbData.is_null() {
            std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
        } else {
            Vec::new()
        };
        LocalFree(output.pbData as HLOCAL);
        Ok(bytes)
    }
}

pub fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB {
            cbData: cipher.len() as u32,
            pbData: cipher.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB { cbData: 0, pbData: null_mut() };
        let ok = CryptUnprotectData(
            &input,
            null_mut(),
            null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        );
        if ok == 0 {
            return Err("DPAPI decryption failed".into());
        }
        let bytes = if output.cbData > 0 && !output.pbData.is_null() {
            std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec()
        } else {
            Vec::new()
        };
        LocalFree(output.pbData as HLOCAL);
        Ok(bytes)
    }
}

// ---------------------------------------------------------------------------
// Window placement, focus restore, file picker
// ---------------------------------------------------------------------------

fn work_area_of(monitor: HMONITOR) -> (i32, i32, i32, i32) {
    unsafe {
        let mut info: MONITORINFO = std::mem::zeroed();
        info.cbSize = size_of::<MONITORINFO>() as u32;
        if GetMonitorInfoW(monitor, &mut info) == 0 {
            let (sx, sy) = (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
            );
            let (sw, sh) = (
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            );
            return (sx, sy, sw, sh);
        }
        let r = info.rcWork;
        (r.left, r.top, r.right - r.left, r.bottom - r.top)
    }
}

/// Work area (screen minus taskbar), in physical pixels, of the monitor under the cursor.
pub fn work_area_at_cursor() -> (i32, i32, i32, i32) {
    unsafe {
        let mut pt: POINT = std::mem::zeroed();
        GetCursorPos(&mut pt);
        let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        work_area_of(monitor)
    }
}

/// Work area of the monitor containing `hwnd` (nearest monitor as fallback).
pub fn work_area_for_hwnd(hwnd: isize) -> (i32, i32, i32, i32) {
    unsafe {
        let monitor = if hwnd != 0 {
            MonitorFromWindow(hwnd as HWND, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
        };
        work_area_of(monitor)
    }
}

/// Give focus back to the window the user was on before Saccade appeared.
pub fn restore_foreground(hwnd: isize) {
    if hwnd == 0 {
        return;
    }
    unsafe {
        SetForegroundWindow(hwnd as HWND);
    }
}

/// Native "Attach image" file picker (PNG/JPEG). Returns None when cancelled.
pub fn pick_image_file() -> Option<std::path::PathBuf> {
    unsafe {
        let mut file_buf = vec![0u16; 1024];
        let filter: Vec<u16> = "Images (PNG, JPEG)\0*.png;*.jpg;*.jpeg\0All files\0*.*\0\0"
            .encode_utf16()
            .collect();
        let title: Vec<u16> = "Attach image"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let mut ofn: OPENFILENAMEW = std::mem::zeroed();
        ofn.lStructSize = size_of::<OPENFILENAMEW>() as u32;
        ofn.hwndOwner = null_mut();
        ofn.lpstrFilter = filter.as_ptr();
        ofn.nFilterIndex = 1;
        ofn.lpstrFile = file_buf.as_mut_ptr();
        ofn.nMaxFile = file_buf.len() as u32;
        ofn.lpstrTitle = title.as_ptr();
        // OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR
        ofn.Flags = 0x0000_1000 | 0x0000_0800 | 0x0000_0008;
        if GetOpenFileNameW(&mut ofn) == 0 {
            return None;
        }
        let len = file_buf.iter().position(|c| *c == 0).unwrap_or(file_buf.len());
        if len == 0 {
            return None;
        }
        Some(std::path::PathBuf::from(String::from_utf16_lossy(&file_buf[..len])))
    }
}

// ---------------------------------------------------------------------------
// Single instance, hand-over between builds, foreground raising
// ---------------------------------------------------------------------------

use std::sync::atomic::AtomicUsize;

/// Named mutex held for the lifetime of the primary instance.
pub const INSTANCE_MUTEX_NAME: &str = "Local\\SaccadeInstance";
/// Signalled by a second launch to bring the running window to the front.
pub const INSTANCE_SHOW_EVENT: &str = "Local\\SaccadeShow";
/// Signalled by an incoming newer build: the running instance exits so its
/// executable can be replaced.
pub const INSTANCE_EXIT_EVENT: &str = "Local\\SaccadeExit";

static INSTANCE_MUTEX: AtomicUsize = AtomicUsize::new(0);

/// Try to become the single Saccade instance. Returns false when another
/// instance already holds the mutex. Fails open (returns true) if the mutex
/// cannot be created at all, so a broken Win32 call never blocks startup.
pub fn acquire_single_instance() -> bool {
    unsafe {
        let name = wide(INSTANCE_MUTEX_NAME);
        let h = CreateMutexW(null_mut(), 0, name.as_ptr());
        if h.is_null() {
            return true;
        }
        let already = GetLastError() == ERROR_ALREADY_EXISTS;
        if already {
            CloseHandle(h);
            return false;
        }
        INSTANCE_MUTEX.store(h as usize, Ordering::SeqCst);
        true
    }
}

/// Signal the running instance: show its window, or exit for replacement.
pub fn signal_running_instance(exit: bool) {
    unsafe {
        let name = wide(if exit { INSTANCE_EXIT_EVENT } else { INSTANCE_SHOW_EVENT });
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if !h.is_null() {
            SetEvent(h);
            CloseHandle(h);
        }
    }
}

/// Create the show/exit events for this instance and listen for signals in a
/// background thread. `on_show` runs on the UI thread's behalf via a callback;
/// an exit signal terminates the process immediately (state is saved as it
/// happens, so nothing is lost).
pub fn spawn_instance_listener(on_show: impl Fn() + Send + 'static) {
    unsafe {
        let show_name = wide(INSTANCE_SHOW_EVENT);
        let exit_name = wide(INSTANCE_EXIT_EVENT);
        let show = CreateEventW(null_mut(), 0, 0, show_name.as_ptr());
        let exit = CreateEventW(null_mut(), 0, 0, exit_name.as_ptr());
        if show.is_null() || exit.is_null() {
            return;
        }
        let handles = [show as usize, exit as usize];
        std::thread::spawn(move || {
            let handles = [handles[0] as HANDLE, handles[1] as HANDLE];
            loop {
                let rc = WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE);
                if rc == WAIT_OBJECT_0 + 1 {
                    std::process::exit(0);
                } else if rc == WAIT_OBJECT_0 {
                    on_show();
                }
            }
        });
    }
}

/// Block until process `pid` exits or `timeout_ms` elapses. Returns true if the
/// process is gone.
pub fn wait_process_exit(pid: u32, timeout_ms: u32) -> bool {
    unsafe {
        let h = OpenProcess(0x0010_0000, 0, pid); // SYNCHRONIZE
        if h.is_null() {
            return true; // not running (or no access: treat as gone)
        }
        let rc = WaitForSingleObject(h, timeout_ms);
        CloseHandle(h);
        rc == WAIT_OBJECT_0
    }
}

/// Force-terminate a process (used only when a superseded instance ignores the
/// exit signal). Returns whether the termination call succeeded.
pub fn kill_process(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = TerminateProcess(h, 1) != 0;
        CloseHandle(h);
        ok
    }
}

struct FindWindowCtx {
    pid: u32,
    found: HWND,
    exact: bool,
}

unsafe extern "system" fn find_own_window_proc(hwnd: HWND, lparam: isize) -> windows_sys::core::BOOL {
    unsafe {
        let ctx = &mut *(lparam as *mut FindWindowCtx);
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid != ctx.pid {
            return 1;
        }
        let mut buf = [0u16; 256];
        let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        if len > 0 {
            let title = String::from_utf16_lossy(&buf[..len as usize]);
            if title == crate::APP_NAME {
                // The real eframe window.
                ctx.found = hwnd;
                ctx.exact = true;
                return 0;
            }
            // The tray/hotkey helper is titled "Saccade Hidden Window"; never
            // mistake it for the visible window.
            if !ctx.exact && title.contains(crate::APP_NAME) && !title.contains("Hidden") {
                ctx.found = hwnd;
            }
        }
        1
    }
}

fn find_own_window() -> HWND {
    let mut ctx = FindWindowCtx {
        pid: unsafe { GetCurrentProcessId() },
        found: null_mut(),
        exact: false,
    };
    unsafe {
        EnumWindows(Some(find_own_window_proc), &mut ctx as *mut _ as isize);
    }
    ctx.found
}

/// True when `hwnd` is Saccade's own window (not the tray/hotkey helper).
pub fn is_own_window(hwnd: isize) -> bool {
    if hwnd == 0 {
        return false;
    }
    let own = find_own_window();
    !own.is_null() && own as isize == hwnd
}

/// Hide Saccade's window immediately with Win32, then wait until the desktop
/// compositor has stopped drawing it. Three things made captures contain
/// Saccade's own window: the egui `Visible(false)` viewport command is applied
/// asynchronously, DWM fades a window out when it is hidden (the fade-out was
/// the translucent ghost in the shot), and a single `DwmFlush` only waits for
/// the next presented frame, not for the end of that fade. So: forbid the
/// transition on our window, hide it, then sample the composited pixels where
/// the window used to be until two consecutive frames agree.
pub fn hide_own_window_now() -> bool {
    unsafe {
        let hwnd = find_own_window();
        if hwnd.is_null() {
            return false;
        }
        let mut rect: RECT = std::mem::zeroed();
        let have_rect = GetWindowRect(hwnd, &mut rect) != 0;
        forbid_transitions(hwnd);
        ShowWindow(hwnd, SW_HIDE);
        for _ in 0..80 {
            if IsWindowVisible(hwnd) == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        if have_rect {
            let (x, y, w, h) = clamp_to_virtual_screen(
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
            );
            if w >= 8 && h >= 8 {
                settle_after_hide(x, y, w, h);
                return true;
            }
        }
        let _ = DwmFlush();
        std::thread::sleep(Duration::from_millis(40));
        let _ = DwmFlush();
        true
    }
}

/// Ask DWM never to animate Saccade's own window: an animated show or hide is
/// what a screen capture must not race against.
fn forbid_transitions(hwnd: HWND) {
    unsafe {
        let disable: i32 = 1;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED as u32,
            &disable as *const i32 as *const core::ffi::c_void,
            size_of::<i32>() as u32,
        );
    }
}

/// Set the no-transition attribute on Saccade's window as soon as it exists, so
/// the very first hide is already instant. Called once at startup.
pub fn forbid_own_window_transitions() -> bool {
    unsafe {
        let hwnd = find_own_window();
        if hwnd.is_null() {
            return false;
        }
        forbid_transitions(hwnd);
        true
    }
}

/// Wait until the composited desktop no longer changes where Saccade was.
/// Probes an interior patch of the old window rectangle: a fade changes the
/// whole window's opacity uniformly, so a small patch detects it while costing
/// a fraction of a full read-back.
fn settle_after_hide(x: i32, y: i32, w: i32, h: i32) {
    let pw = w.min(192);
    let ph = h.min(192);
    let px = x + (w - pw) / 2;
    let py = y + (h - ph) / 2;
    let start = Instant::now();
    let mut prev: Option<Vec<u8>> = None;
    loop {
        unsafe {
            let _ = DwmFlush();
        }
        std::thread::sleep(Duration::from_millis(12));
        let cur = match capture_rect(px, py, pw, ph) {
            Ok(img) => img.into_raw(),
            Err(_) => return,
        };
        if let Some(p) = prev.as_deref() {
            if !super::settle_keep_waiting(
                p,
                &cur,
                start.elapsed().as_millis() as u64,
                SETTLE_MIN_MS,
                SETTLE_MAX_MS,
            ) {
                return;
            }
        }
        prev = Some(cur);
    }
}

/// Minimum time to sample the compositor, so agreement between two frames is
/// judged across several presented frames rather than one lucky pair.
const SETTLE_MIN_MS: u64 = 60;

/// Upper bound for waiting on the compositor; reached only if the underlying
/// desktop keeps changing on its own (video, blinking caret).
const SETTLE_MAX_MS: u64 = 400;

/// Bring Saccade's own window to the foreground and give it keyboard focus.
/// Returns true when it ends up as the foreground window.
pub fn force_foreground_own_window() -> bool {
    unsafe {
        let hwnd = find_own_window();
        if hwnd.is_null() {
            return false;
        }
        let fg = GetForegroundWindow();
        if fg == hwnd && IsIconic(hwnd) == 0 {
            return true;
        }
        let fg_tid = if fg.is_null() { 0 } else { GetWindowThreadProcessId(fg, null_mut()) };
        let cur_tid = GetCurrentThreadId();
        let attached = fg_tid != 0 && fg_tid != cur_tid && AttachThreadInput(cur_tid, fg_tid, 1) != 0;
        // A synthetic Alt press gives this process the right to call
        // SetForegroundWindow even when another app currently owns the
        // foreground and the foreground lock would otherwise be refused.
        keybd_event(VK_MENU as u8, 0, 0, 0);
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
        if IsIconic(hwnd) != 0 {
            // SW_RESTORE un-minimizes and activates the window.
            ShowWindow(hwnd, SW_RESTORE);
        } else {
            ShowWindow(hwnd, SW_SHOW);
        }
        SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        BringWindowToTop(hwnd);
        SetForegroundWindow(hwnd);
        if GetForegroundWindow() != hwnd {
            // Last-resort activation path used by the shell/task switcher.
            SwitchToThisWindow(hwnd, 1);
        }
        if attached {
            AttachThreadInput(cur_tid, fg_tid, 0);
        }
        GetForegroundWindow() == hwnd
    }
}

/// Restore and activate Saccade's window. Safe to call from any thread in
/// this process — notably the hotkey thread, which does not depend on the UI
/// thread rendering a frame before the window can come back from minimized.
pub fn bring_own_window_to_front() -> bool {
    force_foreground_own_window()
}

/// PIDs of running FastFlowLM processes (`flm.exe`, `flm-*`, or a configured
/// executable file name such as `my-flm-server.exe`).
pub fn flm_processes(extra_names: &[String]) -> Vec<u32> {
    let mut pids = Vec::new();
    unsafe {
        use windows_sys::Win32::System::Diagnostics::ToolHelp::*;
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap.is_null() {
            return pids;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut entry) != 0 {
            loop {
                let end = entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if crate::flm::is_flm_process_name(&name, extra_names) {
                    pids.push(entry.th32ProcessID);
                }
                if Process32NextW(snap, &mut entry) == 0 {
                    break;
                }
            }
        }
        CloseHandle(snap);
    }
    pids
}

/// Is a FastFlowLM process (`flm.exe` or similar) already running?
pub fn flm_process_running() -> bool {
    !flm_processes(&[]).is_empty()
}
