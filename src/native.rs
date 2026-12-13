//! Single UI thread, named instance objects, no global hooks or timer resolution changes.
use crate::{
    bridge::Screen,
    motion::{normalize_refresh_hz, Area, Display},
    overlay::{HighResTimer, LayeredWindow},
};
use std::{
    cell::RefCell,
    ffi::OsString,
    mem::size_of,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{LibraryLoader::GetModuleHandleW, Threading::*},
    UI::{
        HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI},
        Shell::*,
        WindowsAndMessaging::*,
    },
};

pub const INSTANCE_PREFIX: &str = r"Local\GifWalker";
const HOST_CLASS_NAME: &str = "GifWalker.DisplayHost";
const ERR_INSTANCE_CREATE: &str = "無法建立單一實例";
const ERR_INSTANCE_SIGNAL: &str = "無法通知現有實例";

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn as_string(buffer: &[u16]) -> String {
    String::from_utf16_lossy(buffer.split(|x| *x == 0).next().unwrap_or_default())
}

fn area(r: RECT) -> Area {
    Area {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

unsafe extern "system" fn collect(m: HMONITOR, _: HDC, _: *mut RECT, data: LPARAM) -> i32 {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(m, &mut info.monitorInfo) == 0 {
        return 1;
    }
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    let hz = if EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode) != 0
    {
        normalize_refresh_hz(mode.dmDisplayFrequency as i32)
    } else {
        60
    };
    let mut dpi_x = 96u32;
    let mut dpi_y = 96u32;
    if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) != 0
        || dpi_x == 0
        || dpi_y == 0
    {
        dpi_x = 96;
        dpi_y = 96;
    }
    let main = info.monitorInfo.dwFlags & 1 != 0;
    let rect = area(info.monitorInfo.rcMonitor);
    let work = area(info.monitorInfo.rcWork);
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return 1;
    }
    let devices = &mut *(data as *mut Vec<(bool, Display)>);
    let id = as_string(&info.szDevice);
    let label = format!(
        "{}{} × {}　{} Hz",
        if main { "主螢幕　" } else { "" },
        rect.right - rect.left,
        rect.bottom - rect.top,
        hz
    );
    let item = Display {
        info: Screen {
            id,
            label,
            left: rect.left,
            right: rect.right,
            top: rect.top,
            bottom: rect.bottom,
        },
        area: rect,
        work,
        hz,
        dpi_x,
        dpi_y,
    };
    devices.push((main, item));
    1
}

pub fn displays() -> Result<Vec<Display>, String> {
    let mut raw: Vec<(bool, Display)> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect),
            &mut raw as *mut _ as isize,
        );
    }
    if raw.is_empty() {
        return Err("無法取得目前螢幕".into());
    }
    raw.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.area.left.cmp(&b.1.area.left))
            .then_with(|| a.1.area.top.cmp(&b.1.area.top))
    });
    let mut list: Vec<Display> = raw.into_iter().map(|(_, d)| d).collect();
    for (index, display) in list.iter_mut().enumerate() {
        display.info.label = format!("螢幕 {}　{}", index + 1, display.info.label);
    }
    Ok(list)
}

fn is_ignored_shell_class(class: &str) -> bool {
    const IGNORED: &[&str] = &[
        "Progman",
        "WorkerW",
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TaskListThumbnailWnd",
        "Windows.UI.Core.CoreWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "MultitaskingViewFrame",
        "XamlExplorerHostIslandWindow",
    ];
    IGNORED.iter().any(|c| c.eq_ignore_ascii_case(class))
}

/// Inspects a Win32 `HWND` for fullscreen bounding-rect coverage.
///
/// # Safety
/// `h` must be null or a valid Win32 window handle.
pub unsafe fn foreground_rect_for_hwnd(h: HWND, allow_own_pid: bool) -> Option<Area> {
    unsafe {
        if h.is_null() || IsIconic(h) != 0 || IsWindowVisible(h) == 0 {
            return None;
        }
        if !allow_own_pid {
            let mut pid = 0;
            GetWindowThreadProcessId(h, &mut pid);
            if pid == std::process::id() {
                return None;
            }
            let mut class = [0u16; 128];
            let len = GetClassNameW(h, class.as_mut_ptr(), 128);
            if len > 0 && is_ignored_shell_class(&as_string(&class)) {
                return None;
            }
        }
        let mut rect = RECT::default();
        if GetWindowRect(h, &mut rect) == 0 {
            return None;
        }
        if rect.right <= rect.left || rect.bottom <= rect.top {
            return None;
        }
        Some(area(rect))
    }
}

pub fn foreground() -> Option<Area> {
    unsafe { foreground_rect_for_hwnd(GetForegroundWindow(), false) }
}

pub struct Instance {
    mutex: HANDLE,
    show: HANDLE,
    exit: HANDLE,
}

impl Instance {
    pub fn acquire(quit: bool) -> Result<Option<Self>, String> {
        Self::acquire_named(INSTANCE_PREFIX, quit)
    }

    pub fn acquire_named(prefix: &str, quit: bool) -> Result<Option<Self>, String> {
        unsafe {
            let show_name = format!("{prefix}.Open.v1");
            let exit_name = format!("{prefix}.Exit.v1");
            let mutex_name = format!("{prefix}.Instance.v1");
            let show = CreateEventW(null(), 0, 0, wide(&show_name).as_ptr());
            let exit = CreateEventW(null(), 0, 0, wide(&exit_name).as_ptr());
            let mutex = CreateMutexW(null(), 0, wide(&mutex_name).as_ptr());
            let existing = GetLastError() == ERROR_ALREADY_EXISTS;
            let this = Self { mutex, show, exit };
            if mutex.is_null() || show.is_null() || exit.is_null() {
                return Err(ERR_INSTANCE_CREATE.into());
            }
            if existing {
                if SetEvent(if quit { exit } else { show }) == 0 {
                    return Err(ERR_INSTANCE_SIGNAL.into());
                }
                return Ok(None);
            }
            if quit {
                return Ok(None);
            }
            Ok(Some(this))
        }
    }

    pub fn poll_signals(&self) {
        unsafe {
            let handles = [self.exit, self.show];
            loop {
                match WaitForMultipleObjects(2, handles.as_ptr(), 0, 0) {
                    x if x == WAIT_OBJECT_0 => emit(Event::Quit),
                    x if x == WAIT_OBJECT_0 + 1 => emit(Event::Open),
                    _ => break,
                }
            }
        }
    }

    pub fn wait(&self, timer: &HighResTimer, delay: Duration) {
        if delay.is_zero() {
            self.poll_signals();
            return;
        }
        unsafe {
            let due = -((delay.as_nanos() / 100).max(1) as i64);
            let mut handles = [self.exit, self.show, timer.handle];
            let armed = SetWaitableTimer(timer.handle, &due, 0, None, null(), 0) != 0;
            let result = MsgWaitForMultipleObjectsEx(
                if armed { 3 } else { 2 },
                handles.as_mut_ptr(),
                if armed {
                    INFINITE
                } else {
                    (delay.as_millis() as u32).max(1)
                },
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
            match result {
                x if x == WAIT_OBJECT_0 => emit(Event::Quit),
                x if x == WAIT_OBJECT_0 + 1 => emit(Event::Open),
                WAIT_FAILED => emit(Event::Quit),
                _ => {}
            }
        }
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            for h in [self.mutex, self.show, self.exit] {
                if !h.is_null() {
                    CloseHandle(h);
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Open,
    Displays,
    Quit,
    Drop(Option<PathBuf>),
}

thread_local! {
    static EVENTS: RefCell<Vec<Event>> = const { RefCell::new(Vec::new()) };
}

fn emit(ev: Event) {
    EVENTS.with(|q| q.borrow_mut().push(ev));
}

pub fn events() -> Vec<Event> {
    EVENTS.with(|q| q.take())
}

pub(crate) unsafe fn overlay_event(h: HWND, msg: u32, w: WPARAM) -> Option<LRESULT> {
    match msg {
        WM_MOUSEACTIVATE => Some(MA_NOACTIVATE as isize),
        WM_NCHITTEST if GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0 => {
            Some(HTTRANSPARENT as isize)
        }
        WM_LBUTTONDBLCLK => {
            if GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT == 0 {
                emit(Event::Open);
            }
            Some(0)
        }
        WM_DROPFILES => {
            let drop = w as HDROP;
            let click_through = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT != 0;
            let mut path = None;
            if !click_through {
                let count = DragQueryFileW(drop, u32::MAX, null_mut(), 0);
                if count == 1 {
                    let len = DragQueryFileW(drop, 0, null_mut(), 0);
                    if len > 0 && len <= 32767 {
                        let mut buf = vec![0u16; len as usize + 1];
                        if DragQueryFileW(drop, 0, buf.as_mut_ptr(), len + 1) == len {
                            path = Some(PathBuf::from(OsString::from_wide(&buf[..len as usize])));
                        }
                    }
                }
            }
            DragFinish(drop);
            if !click_through {
                emit(Event::Drop(path));
            }
            Some(0)
        }
        WM_CLOSE => Some(0),
        _ => None,
    }
}

impl LayeredWindow {
    pub(crate) fn configure(&self, pass: bool, top: bool) {
        unsafe {
            let old = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32;
            let next = if pass {
                old | WS_EX_TRANSPARENT
            } else {
                old & !WS_EX_TRANSPARENT
            };
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next as isize);
            DragAcceptFiles(self.hwnd, i32::from(!pass));
            SetWindowPos(
                self.hwnd,
                if top { HWND_TOPMOST } else { HWND_NOTOPMOST },
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }
}

unsafe extern "system" fn host_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_DPICHANGED => emit(Event::Displays),
        WM_CLOSE | WM_ENDSESSION => emit(Event::Quit),
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}

/// Hidden top-level host window that receives display/DPI/work-area broadcasts
/// without registering a duplicate tray icon (`ui::tray::Tray` owns the tray icon).
pub struct HostWindow {
    hwnd: HWND,
}

impl HostWindow {
    pub fn create() -> Result<Self, String> {
        unsafe {
            let module = GetModuleHandleW(null());
            let name = wide(HOST_CLASS_NAME);
            let cls = WNDCLASSW {
                lpfnWndProc: Some(host_proc),
                hInstance: module,
                lpszClassName: name.as_ptr(),
                ..Default::default()
            };
            if RegisterClassW(&cls) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                return Err("無法註冊顯示事件視窗類別".into());
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                name.as_ptr(),
                name.as_ptr(),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                null_mut(),
                null_mut(),
                module,
                null(),
            );
            if hwnd.is_null() {
                return Err("無法建立顯示事件視窗".into());
            }
            Ok(Self { hwnd })
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }
}

impl Drop for HostWindow {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
                self.hwnd = null_mut();
            }
        }
    }
}

/// Sends a directory or file to the Windows Recycle Bin (no permanent deletion).
pub fn recycle_path(path: &Path) -> bool {
    if !path.exists() {
        return true;
    }
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    from.push(0);
    from.push(0); // double NUL terminated per SHFILEOPSTRUCTW contract
    let mut op = SHFILEOPSTRUCTW {
        hwnd: null_mut(),
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: null(),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: null_mut(),
        lpszProgressTitle: null(),
    };
    unsafe { SHFileOperationW(&mut op) == 0 }
}
