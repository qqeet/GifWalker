use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::OnceLock;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_CLASS_ALREADY_EXISTS, HANDLE, HWND, LPARAM, LRESULT, POINT,
    SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, AC_SRC_ALPHA,
    AC_SRC_OVER, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HBITMAP, HDC,
    HGDIOBJ,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    CreateWaitableTimerExW, CreateWaitableTimerW, SetWaitableTimer, WaitForSingleObject,
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, INFINITE, TIMER_ALL_ACCESS,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetCursorPos,
    GetSystemMetrics, PeekMessageW, RegisterClassW, ShowWindow, TranslateMessage,
    UpdateLayeredWindow, CS_DBLCLKS, MSG, PM_REMOVE, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_HIDE, SW_SHOWNOACTIVATE, ULW_ALPHA, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::scale::mirror_bgra_horizontal;

static CLASS_REGISTERED: OnceLock<Result<(), String>> = OnceLock::new();

fn class_name_wide() -> Vec<u16> {
    const NAME: &str = "GifWalker.Layered\0";
    NAME.encode_utf16().collect()
}

unsafe extern "system" fn overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    crate::native::overlay_event(hwnd, msg, wparam)
        .unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
}

pub fn init_dpi_awareness() {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

fn ensure_window_class() -> Result<(), String> {
    CLASS_REGISTERED
        .get_or_init(|| unsafe {
            let hinstance = GetModuleHandleW(null());
            let cls = class_name_wide();
            let wc = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(overlay_wnd_proc),
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: hinstance,
                hIcon: null_mut(),
                hCursor: null_mut(),
                hbrBackground: null_mut(),
                lpszMenuName: null(),
                lpszClassName: cls.as_ptr(),
            };
            if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err("RegisterClassW failed".to_string());
            }
            Ok(())
        })
        .clone()
}

pub fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    unsafe {
        let x = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let y = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
        let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
        (x, y, w, h)
    }
}

pub fn cursor_pos() -> Option<(i32, i32)> {
    let mut pt = POINT { x: 0, y: 0 };
    unsafe {
        if GetCursorPos(&mut pt) != 0 {
            Some((pt.x, pt.y))
        } else {
            None
        }
    }
}

pub fn pump_messages() {
    let mut msg: MSG = unsafe { std::mem::zeroed() };
    unsafe {
        while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

pub struct LayeredWindow {
    pub(crate) hwnd: HWND,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    bits: *mut u8,
    width: i32,
    height: i32,
    source_alpha: u8,
    visible: bool,
    last_x: Option<i32>,
    last_y: Option<i32>,
    present_calls: u64,
    move_calls: u64,
}

impl LayeredWindow {
    pub fn new(width: u32, height: u32, x: i32, y: i32) -> Result<Self, String> {
        Self::create(width, height, x, y, 255)
    }

    /// Creates a real Win32 layered window with `SourceConstantAlpha = 0` so it
    /// exercises full native windowing, geometry, and hit-testing without being visible.
    pub fn new_hidden(width: u32, height: u32, x: i32, y: i32) -> Result<Self, String> {
        Self::create(width, height, x, y, 0)
    }

    fn create(width: u32, height: u32, x: i32, y: i32, source_alpha: u8) -> Result<Self, String> {
        ensure_window_class()?;
        let w = width.max(1) as i32;
        let h = height.max(1) as i32;

        unsafe {
            let hinstance = GetModuleHandleW(null());
            let cls = class_name_wide();
            let ex_style = WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST;
            let hwnd = CreateWindowExW(
                ex_style,
                cls.as_ptr(),
                null(),
                WS_POPUP,
                x,
                y,
                w,
                h,
                null_mut(),
                null_mut(),
                hinstance,
                null(),
            );
            if hwnd.is_null() {
                return Err("CreateWindowExW failed".to_string());
            }

            let mem_dc = CreateCompatibleDC(null_mut());
            if mem_dc.is_null() {
                DestroyWindow(hwnd);
                return Err("CreateCompatibleDC failed".to_string());
            }

            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w,
                    biHeight: -h, // top-down DIB
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB,
                    biSizeImage: 0,
                    biXPelsPerMeter: 0,
                    biYPelsPerMeter: 0,
                    biClrUsed: 0,
                    biClrImportant: 0,
                },
                bmiColors: [std::mem::zeroed()],
            };

            let mut bits: *mut c_void = null_mut();
            let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            if dib.is_null() || bits.is_null() {
                DeleteDC(mem_dc);
                DestroyWindow(hwnd);
                return Err("CreateDIBSection failed".to_string());
            }

            let old_obj = SelectObject(mem_dc, dib as HGDIOBJ);
            Ok(Self {
                hwnd,
                mem_dc,
                dib,
                old_obj,
                bits: bits.cast::<u8>(),
                width: w,
                height: h,
                source_alpha,
                visible: false,
                last_x: None,
                last_y: None,
                present_calls: 0,
                move_calls: 0,
            })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn is_visible(&self) -> bool {
        self.visible
    }

    pub fn present_calls(&self) -> u64 {
        self.present_calls
    }

    pub fn move_calls(&self) -> u64 {
        self.move_calls
    }

    pub fn reset_counters(&mut self) {
        self.present_calls = 0;
        self.move_calls = 0;
    }

    pub fn copy_bits(&self) -> (u32, u32, Vec<u8>) {
        let len = (self.width as usize) * (self.height as usize) * 4;
        let bytes = unsafe { std::slice::from_raw_parts(self.bits, len).to_vec() };
        (self.width as u32, self.height as u32, bytes)
    }

    pub fn show_no_activate(&mut self) {
        unsafe {
            ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.visible = true;
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn present(&mut self, bgra: &[u8], mirrored: bool, x: i32, y: i32) -> Result<(), String> {
        let byte_len = (self.width as usize) * (self.height as usize) * 4;
        if bgra.len() != byte_len {
            return Err("frame buffer size mismatch".to_string());
        }
        unsafe {
            let dst = std::slice::from_raw_parts_mut(self.bits, byte_len);
            if mirrored {
                mirror_bgra_horizontal(bgra, dst, self.width as usize, self.height as usize);
            } else {
                dst.copy_from_slice(bgra);
            }

            let pt_dst = POINT { x, y };
            let size = SIZE {
                cx: self.width,
                cy: self.height,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: self.source_alpha,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            let ok = UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &pt_dst,
                &size,
                self.mem_dc,
                &pt_src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if ok == 0 {
                return Err("UpdateLayeredWindow present failed".to_string());
            }
        }
        self.last_x = Some(x);
        self.last_y = Some(y);
        self.present_calls += 1;
        Ok(())
    }

    /// Moves the layered window only when integer coordinates actually changed (coalescing).
    pub fn move_to(&mut self, x: i32, y: i32) -> Result<bool, String> {
        if self.last_x == Some(x) && self.last_y == Some(y) {
            return Ok(false);
        }
        unsafe {
            let pt_dst = POINT { x, y };
            let ok = UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &pt_dst,
                null(),
                null_mut(),
                null(),
                0,
                null(),
                0,
            );
            if ok == 0 {
                return Err("UpdateLayeredWindow move failed".to_string());
            }
        }
        self.last_x = Some(x);
        self.last_y = Some(y);
        self.move_calls += 1;
        Ok(true)
    }
}

impl Drop for LayeredWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.mem_dc.is_null() && !self.old_obj.is_null() {
                SelectObject(self.mem_dc, self.old_obj);
            }
            if !self.dib.is_null() {
                DeleteObject(self.dib as HGDIOBJ);
            }
            if !self.mem_dc.is_null() {
                DeleteDC(self.mem_dc);
            }
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
        }
    }
}

pub struct HighResTimer {
    pub(crate) handle: HANDLE,
    high_res: bool,
}

impl HighResTimer {
    pub fn new() -> Result<Self, String> {
        unsafe {
            let mut high_res = true;
            let mut h = CreateWaitableTimerExW(
                null(),
                null(),
                CREATE_WAITABLE_TIMER_HIGH_RESOLUTION,
                TIMER_ALL_ACCESS,
            );
            if h.is_null() {
                high_res = false;
                h = CreateWaitableTimerW(null(), 0, null());
            }
            if h.is_null() {
                return Err("CreateWaitableTimer failed".to_string());
            }
            Ok(Self {
                handle: h,
                high_res,
            })
        }
    }

    pub fn is_high_resolution(&self) -> bool {
        self.high_res
    }

    pub fn wait(&self, dur: Duration) {
        let ticks = (dur.as_nanos() / 100).max(1) as i64;
        let due_time = -ticks;
        unsafe {
            if SetWaitableTimer(self.handle, &due_time, 0, None, null(), 0) != 0 {
                WaitForSingleObject(self.handle, INFINITE);
            }
        }
    }
}

impl Drop for HighResTimer {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.is_null() {
                CloseHandle(self.handle);
            }
        }
    }
}
