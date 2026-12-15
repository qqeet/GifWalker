//! Single UI thread, named instance objects, no global hooks or timer resolution changes.
use crate::{
    bridge::Screen,
    motion::{normalize_dpi, normalize_refresh_hz, Area, Display, DEFAULT_DPI},
    overlay::{HighResTimer, LayeredWindow},
};
use std::{
    cell::RefCell,
    ffi::{c_void, OsString},
    mem::size_of,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::OnceLock,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::Gdi::*,
    System::{
        LibraryLoader::{
            GetModuleHandleW, GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
        },
        Threading::*,
    },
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

#[derive(Clone, Debug)]
struct RawDisplay {
    is_primary: bool,
    display: Display,
    queried_dpi: Option<(u32, u32)>,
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
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    let queried_dpi = if GetDpiForMonitor(m, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) == 0
        && dpi_x > 0
        && dpi_y > 0
    {
        Some((dpi_x, dpi_y))
    } else {
        None
    };
    let main = info.monitorInfo.dwFlags & 1 != 0;
    let rect = area(info.monitorInfo.rcMonitor);
    let work = area(info.monitorInfo.rcWork);
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return 1;
    }
    let devices = &mut *(data as *mut Vec<RawDisplay>);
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
        dpi_x: DEFAULT_DPI,
        dpi_y: DEFAULT_DPI,
    };
    devices.push(RawDisplay {
        is_primary: main,
        display: item,
        queried_dpi,
    });
    1
}

fn finalize_displays(mut raw: Vec<RawDisplay>) -> Result<Vec<Display>, String> {
    if raw.is_empty() {
        return Err("無法取得目前螢幕".into());
    }
    raw.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.display.area.left.cmp(&b.display.area.left))
            .then_with(|| a.display.area.top.cmp(&b.display.area.top))
    });
    let primary_dpi = raw[0]
        .queried_dpi
        .map(|(x, y)| (normalize_dpi(x), normalize_dpi(y)))
        .unwrap_or((DEFAULT_DPI, DEFAULT_DPI));
    let list: Vec<Display> = raw
        .into_iter()
        .enumerate()
        .map(|(index, mut item)| {
            let (dpi_x, dpi_y) = item
                .queried_dpi
                .map(|(x, y)| (normalize_dpi(x), normalize_dpi(y)))
                .unwrap_or(primary_dpi);
            item.display.dpi_x = dpi_x;
            item.display.dpi_y = dpi_y;
            item.display.info.label = format!("螢幕 {}　{}", index + 1, item.display.info.label);
            item.display
        })
        .collect();
    Ok(list)
}

pub fn displays() -> Result<Vec<Display>, String> {
    let mut raw: Vec<RawDisplay> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            null_mut(),
            null(),
            Some(collect),
            &mut raw as *mut _ as isize,
        );
    }
    finalize_displays(raw)
}

/// Resolves the Win32 monitor device name and bounds currently hosting `hwnd`.
///
/// # Safety
/// `hwnd` must be null or a valid Win32 window handle.
pub(crate) unsafe fn monitor_for_hwnd(hwnd: HWND) -> Option<(String, Area)> {
    if hwnd.is_null() {
        return None;
    }
    let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
    if mon.is_null() {
        return None;
    }
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if GetMonitorInfoW(mon, &mut info.monitorInfo) == 0 {
        return None;
    }
    let rect = area(info.monitorInfo.rcMonitor);
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some((as_string(&info.szDevice), rect))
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
    OverlayDpi { hwnd: usize, dpi_x: u32, dpi_y: u32 },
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
        WM_DPICHANGED => {
            let dpi_x = (w & 0xffff) as u32;
            let dpi_y = ((w >> 16) & 0xffff) as u32;
            emit(Event::OverlayDpi {
                hwnd: h as usize,
                dpi_x,
                dpi_y,
            });
            Some(0)
        }
        WM_CLOSE => Some(0),
        _ => None,
    }
}

/// Maximum top-level windows inspected above an overlay via `GW_HWNDPREV`.
pub const MAX_ZORDER_WALK: usize = 128;

const DWMWA_CLOAKED: u32 = 14;

type DwmGetWindowAttributeFn = unsafe extern "system" fn(
    hwnd: HWND,
    dw_attribute: u32,
    pv_attribute: *mut c_void,
    cb_attribute: u32,
) -> i32;

fn dwm_get_window_attribute() -> Option<DwmGetWindowAttributeFn> {
    static FN: OnceLock<Option<DwmGetWindowAttributeFn>> = OnceLock::new();
    *FN.get_or_init(|| unsafe {
        let name = wide("dwmapi.dll");
        let module = LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if module.is_null() {
            return None;
        }
        let proc = GetProcAddress(module, c"DwmGetWindowAttribute".as_ptr().cast::<u8>())?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            DwmGetWindowAttributeFn,
        >(proc))
    })
}

unsafe fn is_window_cloaked(hwnd: HWND) -> bool {
    let Some(func) = dwm_get_window_attribute() else {
        return false;
    };
    let mut cloaked: u32 = 0;
    let hr = func(
        hwnd,
        DWMWA_CLOAKED,
        (&mut cloaked as *mut u32).cast::<c_void>(),
        size_of::<u32>() as u32,
    );
    hr == 0 && cloaked != 0
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AboveWindow {
    pub hwnd: usize,
    pub visible: bool,
    pub iconic: bool,
    pub topmost: bool,
    pub cloaked: bool,
    pub empty_rect: bool,
    pub child: bool,
    pub class_name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TopmostSnapshot {
    pub visible: bool,
    pub iconic: bool,
    pub has_topmost_flag: bool,
    pub normal_window_above: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopmostDrift {
    Healthy,
    ExternallyHidden,
    Minimized,
    TopmostFlagLost,
    NormalWindowAbove(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TopmostRestoreAction {
    AssertTopmost,
    BounceTopmost,
    ShowAndAssertTopmost,
}

pub fn is_ignored_zorder_system_class(class: &str) -> bool {
    const IGNORED: &[&str] = &[
        "Shell_TrayWnd",
        "Shell_SecondaryTrayWnd",
        "NotifyIconOverflowWindow",
        "TaskListThumbnailWnd",
        "Windows.UI.Core.CoreWindow",
        "TopLevelWindowForOverflowXamlIsland",
        "MultitaskingViewFrame",
        "XamlExplorerHostIslandWindow",
        "ImmersiveLauncher",
        "ApplicationManager_ImmersiveShellWindow",
        "EdgeUiInputTopWndClass",
        "ForegroundStaging",
        "Windows.UI.Input.InputSite.WindowClass",
        "MSCTFIME UI",
        "IME",
        "#32768",
        "tooltips_class32",
        "SysShadow",
    ];
    IGNORED.iter().any(|c| c.eq_ignore_ascii_case(class))
}

pub fn is_offending_normal_window_above(w: &AboveWindow) -> bool {
    w.visible
        && !w.iconic
        && !w.topmost
        && !w.cloaked
        && !w.empty_rect
        && !w.child
        && !is_ignored_zorder_system_class(&w.class_name)
}

pub fn find_normal_window_above(above: &[AboveWindow]) -> Option<usize> {
    above
        .iter()
        .take(MAX_ZORDER_WALK)
        .find(|w| is_offending_normal_window_above(w))
        .map(|w| w.hwnd)
}

pub fn classify_topmost_drift(snapshot: &TopmostSnapshot) -> TopmostDrift {
    if snapshot.iconic {
        TopmostDrift::Minimized
    } else if !snapshot.visible {
        TopmostDrift::ExternallyHidden
    } else if !snapshot.has_topmost_flag {
        TopmostDrift::TopmostFlagLost
    } else if let Some(blocker) = snapshot.normal_window_above {
        TopmostDrift::NormalWindowAbove(blocker)
    } else {
        TopmostDrift::Healthy
    }
}

pub trait TopmostOps {
    /// # Safety
    /// `hwnd` must be null or a valid Win32 window handle.
    unsafe fn inspect(&mut self, hwnd: HWND) -> TopmostSnapshot;

    /// # Safety
    /// `hwnd` must be null or a valid Win32 window handle.
    unsafe fn restore(&mut self, hwnd: HWND, action: TopmostRestoreAction);
}

#[derive(Default)]
pub struct Win32TopmostOps;

impl TopmostOps for Win32TopmostOps {
    unsafe fn inspect(&mut self, hwnd: HWND) -> TopmostSnapshot {
        unsafe { inspect_topmost_win32(hwnd) }
    }

    unsafe fn restore(&mut self, hwnd: HWND, action: TopmostRestoreAction) {
        unsafe { restore_topmost_win32(hwnd, action) }
    }
}

/// Inspects live Win32 Z-order and visibility state for an overlay window.
///
/// # Safety
/// `hwnd` must be null or a valid Win32 window handle.
pub unsafe fn inspect_topmost_win32(hwnd: HWND) -> TopmostSnapshot {
    unsafe {
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return TopmostSnapshot {
                visible: true,
                iconic: false,
                has_topmost_flag: true,
                normal_window_above: None,
            };
        }
        let visible = IsWindowVisible(hwnd) != 0;
        let iconic = IsIconic(hwnd) != 0;
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let has_topmost_flag = (ex & WS_EX_TOPMOST) != 0;
        if iconic || !visible || !has_topmost_flag {
            return TopmostSnapshot {
                visible,
                iconic,
                has_topmost_flag,
                normal_window_above: None,
            };
        }

        let mut normal_window_above = None;
        let mut cur = hwnd;
        for _ in 0..MAX_ZORDER_WALK {
            let prev = GetWindow(cur, GW_HWNDPREV);
            if prev.is_null() || prev == cur || prev == hwnd {
                break;
            }
            cur = prev;

            if IsWindowVisible(prev) == 0 || IsIconic(prev) != 0 {
                continue;
            }
            let other_ex = GetWindowLongPtrW(prev, GWL_EXSTYLE) as u32;
            if (other_ex & WS_EX_TOPMOST) != 0 {
                continue;
            }
            let other_style = GetWindowLongPtrW(prev, GWL_STYLE) as u32;
            if (other_style & WS_CHILD) != 0 {
                continue;
            }
            let mut rect = RECT::default();
            if GetWindowRect(prev, &mut rect) == 0
                || rect.right <= rect.left
                || rect.bottom <= rect.top
            {
                continue;
            }
            if is_window_cloaked(prev) {
                continue;
            }
            let mut class_buf = [0u16; 128];
            let len = GetClassNameW(prev, class_buf.as_mut_ptr(), class_buf.len() as i32);
            let class_name = if len > 0 {
                as_string(&class_buf)
            } else {
                String::new()
            };
            if is_ignored_zorder_system_class(&class_name) {
                continue;
            }
            normal_window_above = Some(prev as usize);
            break;
        }

        TopmostSnapshot {
            visible,
            iconic,
            has_topmost_flag,
            normal_window_above,
        }
    }
}

/// Restores topmost Z-order (and visibility when requested) without activating or moving `hwnd`.
///
/// # Safety
/// `hwnd` must be null or a valid Win32 window handle.
pub unsafe fn restore_topmost_win32(hwnd: HWND, action: TopmostRestoreAction) {
    unsafe {
        if hwnd.is_null() || IsWindow(hwnd) == 0 {
            return;
        }
        const FLAGS: u32 = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        match action {
            TopmostRestoreAction::AssertTopmost => {
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
            }
            TopmostRestoreAction::BounceTopmost => {
                SetWindowPos(hwnd, HWND_NOTOPMOST, 0, 0, 0, 0, FLAGS);
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
            }
            TopmostRestoreAction::ShowAndAssertTopmost => {
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, FLAGS);
            }
        }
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
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }

    pub(crate) fn assert_topmost(&self) {
        unsafe { restore_topmost_win32(self.hwnd, TopmostRestoreAction::AssertTopmost) }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_display(
        id: &str,
        left: i32,
        width: i32,
        is_primary: bool,
        queried_dpi: Option<(u32, u32)>,
    ) -> RawDisplay {
        let rect = Area {
            left,
            top: 0,
            right: left + width,
            bottom: 1080,
        };
        RawDisplay {
            is_primary,
            display: Display {
                info: Screen {
                    id: id.into(),
                    label: format!(
                        "{}{} × 1080　60 Hz",
                        if is_primary { "主螢幕　" } else { "" },
                        width
                    ),
                    left: rect.left,
                    right: rect.right,
                    top: rect.top,
                    bottom: rect.bottom,
                },
                area: rect,
                work: rect,
                hz: 60,
                dpi_x: DEFAULT_DPI,
                dpi_y: DEFAULT_DPI,
            },
            queried_dpi,
        }
    }

    #[test]
    fn secondary_dpi_query_failure_inherits_primary_dpi_and_preserves_primary_selection() {
        // Secondary at negative origin enumerated first with failed DPI query; primary at 144 DPI.
        let list = finalize_displays(vec![
            raw_display(r"\\.\DISPLAY2", -1920, 1920, false, None),
            raw_display(r"\\.\DISPLAY3", 3840, 1920, false, Some((192, 192))),
            raw_display(r"\\.\DISPLAY1", 0, 3840, true, Some((144, 144))),
        ])
        .unwrap();

        assert_eq!(list[0].info.id, r"\\.\DISPLAY1");
        assert!(list[0].info.label.contains("主螢幕"));
        assert_eq!((list[0].dpi_x, list[0].dpi_y), (144, 144));

        // Failing secondary inherits primary DPI (144, 144), avoiding false scaling to 96.
        assert_eq!(list[1].info.id, r"\\.\DISPLAY2");
        assert_eq!((list[1].dpi_x, list[1].dpi_y), (144, 144));

        // Secondary with valid query keeps its own DPI.
        assert_eq!(list[2].info.id, r"\\.\DISPLAY3");
        assert_eq!((list[2].dpi_x, list[2].dpi_y), (192, 192));

        // Anisotropic primary DPI is inherited accurately by failing secondary.
        let aniso = finalize_displays(vec![
            raw_display(r"\\.\DISPLAY1", 0, 1920, true, Some((120, 144))),
            raw_display(r"\\.\DISPLAY2", 1920, 1920, false, None),
        ])
        .unwrap();
        assert_eq!((aniso[1].dpi_x, aniso[1].dpi_y), (120, 144));

        // If primary itself fails query, primary falls back to 96 and failing secondary matches 96.
        let pri_fail = finalize_displays(vec![
            raw_display(r"\\.\DISPLAY1", 0, 1920, true, None),
            raw_display(r"\\.\DISPLAY2", 1920, 1920, false, None),
            raw_display(r"\\.\DISPLAY3", 3840, 1920, false, Some((144, 144))),
        ])
        .unwrap();
        assert_eq!(
            (pri_fail[0].dpi_x, pri_fail[0].dpi_y),
            (DEFAULT_DPI, DEFAULT_DPI)
        );
        assert_eq!(
            (pri_fail[1].dpi_x, pri_fail[1].dpi_y),
            (DEFAULT_DPI, DEFAULT_DPI)
        );
        assert_eq!((pri_fail[2].dpi_x, pri_fail[2].dpi_y), (144, 144));
    }
}
