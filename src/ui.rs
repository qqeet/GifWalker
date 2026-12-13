//! Main-thread native settings editor. The controller owns committed state and image bytes.
//! Win32 callbacks queue edits rather than borrowing the owner during reentrant messages.
use crate::bridge::{Action, Screen};
use crate::profile::{CursorFacingMode, CursorFollowMode, Role, Settings, SourceFacing, WalkMode};
use std::{
    cell::{Cell, RefCell},
    ffi::OsString,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{Dialogs::*, *},
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            Shell::{DragAcceptFiles, DragFinish, DragQueryFileW},
            WindowsAndMessaging::*,
        },
    },
};

mod draw;
mod picker;
pub mod tray;
use draw::View;

const TBM_GETPOS: u32 = WM_USER;

// Logical px at 96 DPI. The title/tab and footer stay put while the settings pane scrolls.
const WIDTH: i32 = 656;
const HEAD: i32 = 96;
const BODY: i32 = 504;
const FOOT: i32 = 108;
const HEIGHT: i32 = HEAD + BODY + FOOT;
const CLASS: *const u16 = w!("GifWalker.Editor");
const TITLE: *const u16 = w!("GifWalker · 角色設定");
#[cfg(test)]
const TITLE_TEXT: &str = "GifWalker · 角色設定";
const STYLE: u32 = WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;

const DESK: i32 = 101;
const CURSOR: i32 = 102;
const TAB_D: i32 = 103;
const TAB_C: i32 = 104;
const PICK: i32 = 105;
const RESET: i32 = 106;
const RIGHT: i32 = 107;
const LEFT: i32 = 108;
const DISPLAY: i32 = 109;
const BAR: i32 = 110;
const SEGMENT: i32 = 111;
const RANGE: i32 = 112;
const CLIP: i32 = 113;
const THROUGH: i32 = 114;
const ABOVE: i32 = 115;
const INSTANT: i32 = 116;
const SMOOTH: i32 = 117;
const FIXED: i32 = 118;
const FLIP: i32 = 119;
const FULL: i32 = 120;
const LOGIN: i32 = 121;
const CANCEL: i32 = 122;
const APPLY: i32 = 123;
const SAVE: i32 = 124;
const BASE: i32 = 200;
const EDIT: i32 = 300;
const PANE: i32 = 400;

#[derive(Clone, Copy)]
struct Numeric {
    label: &'static str,
    unit: &'static str,
    y: i32,
    low: i32,
    high: i32,
}
const NUMBERS: [Numeric; 7] = [
    Numeric {
        label: "角色高度",
        unit: "px",
        y: 184,
        low: 24,
        high: 320,
    },
    Numeric {
        label: "移動速度",
        unit: "px/s",
        y: 224,
        low: 10,
        high: 400,
    },
    Numeric {
        label: "垂直偏移",
        unit: "px",
        y: 360,
        low: -320,
        high: 320,
    },
    Numeric {
        label: "精靈高度",
        unit: "px",
        y: 184,
        low: 16,
        high: 256,
    },
    Numeric {
        label: "水平偏移 X",
        unit: "px",
        y: 224,
        low: -320,
        high: 320,
    },
    Numeric {
        label: "垂直偏移 Y",
        unit: "px",
        y: 264,
        low: -320,
        high: 320,
    },
    Numeric {
        label: "平滑延遲",
        unit: "ms",
        y: 364,
        low: 20,
        high: 500,
    },
];
fn values(s: &Settings) -> [i32; 7] {
    [
        s.size_px,
        s.speed_px_per_sec.round() as i32,
        s.vertical_offset_px,
        s.cursor_size_px,
        s.cursor_offset_x_px,
        s.cursor_offset_y_px,
        s.cursor_lag_ms,
    ]
}
fn set_number(s: &mut Settings, k: usize, n: i32) {
    let n = n.clamp(NUMBERS[k].low, NUMBERS[k].high);
    match k {
        0 => s.size_px = n,
        1 => s.speed_px_per_sec = n as f64,
        2 => s.vertical_offset_px = n,
        3 => s.cursor_size_px = n,
        4 => s.cursor_offset_x_px = n,
        5 => s.cursor_offset_y_px = n,
        _ => s.cursor_lag_ms = n,
    }
}
fn original(s: &Settings, cursor: bool) -> SourceFacing {
    if cursor {
        s.cursor_original_facing
    } else {
        s.original_facing
    }
}
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn px(n: i32, dpi: u32) -> i32 {
    (n as f64 * dpi as f64 / 96.).round() as i32
}
fn dip(n: i32, dpi: u32) -> i32 {
    (n as f64 * 96. / dpi.max(1) as f64).round() as i32
}
unsafe fn text(hwnd: HWND) -> String {
    let mut buf = vec![0u16; GetWindowTextLengthW(hwnd) as usize + 1];
    let len = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
    String::from_utf16_lossy(&buf[..len as usize])
}
unsafe fn client(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    GetClientRect(hwnd, &mut rect);
    rect
}
unsafe fn place(hwnd: HWND, r: [i32; 4], dpi: u32) {
    let [x, y, w, h] = r.map(|v| px(v, dpi));
    SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
}
enum Event {
    Command(i32),
    EditText(usize),
    Slide(usize, i32),
    Drop(Option<PathBuf>),
    Scroll(i32),
    ScrollTo(i32),
    Dpi(u32, RECT),
    Done(Option<picker::Range>),
    Focus(HWND),
}
struct Shared {
    events: RefCell<Vec<Event>>,
    view: RefCell<View>,
    suppress: Cell<bool>,
    picking: RefCell<picker::Picker>,
}
impl Shared {
    fn send(&self, e: Event) {
        if !self.suppress.get() {
            if let Ok(mut events) = self.events.try_borrow_mut() {
                events.push(e);
            }
        }
    }
}
unsafe fn take_drop(w: usize) -> Option<PathBuf> {
    let h = w as *mut _;
    let res = if DragQueryFileW(h, u32::MAX, null_mut(), 0) == 1 {
        let n = DragQueryFileW(h, 0, null_mut(), 0);
        let mut path = vec![0; n as usize + 1];
        if n > 0 && DragQueryFileW(h, 0, path.as_mut_ptr(), n + 1) == n {
            Some(PathBuf::from(OsString::from_wide(&path[..n as usize])))
        } else {
            None
        }
    } else {
        None
    };
    DragFinish(h);
    res
}
unsafe extern "system" fn wnd(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        let ptr = create.lpCreateParams as *const Shared;
        if !ptr.is_null() {
            Rc::increment_strong_count(ptr);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        }
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
    let Some(shared) = ptr.as_ref() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    let pane = GetDlgCtrlID(hwnd) == PANE && GetWindowLongW(hwnd, GWL_STYLE) as u32 & WS_CHILD != 0;
    match msg {
        WM_CLOSE => shared.send(Event::Command(CANCEL)),
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            if let Ok(view) = shared.view.try_borrow() {
                view.paint(dc, hwnd, pane);
            }
            EndPaint(hwnd, &ps);
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT => {
            SetBkMode(w as HDC, TRANSPARENT as i32);
            SetTextColor(w as HDC, draw::INK);
            return GetStockObject(WHITE_BRUSH) as isize;
        }
        WM_DRAWITEM if l != 0 => {
            if let Ok(view) = shared.view.try_borrow() {
                view.button(&*(l as *const DRAWITEMSTRUCT));
            }
            return 1;
        }
        WM_COMMAND => {
            let id = (w & 0xffff) as i32;
            let code = ((w >> 16) & 0xffff) as u32;
            if (EDIT..EDIT + 7).contains(&id) && code == EN_CHANGE {
                shared.send(Event::EditText((id - EDIT) as usize));
            } else if (id == DISPLAY && code == CBN_SELCHANGE)
                || ((EDIT..EDIT + 7).contains(&id) && code == EN_KILLFOCUS)
                || ((DESK..=SAVE).contains(&id) && id != DISPLAY && code == 0)
            {
                shared.send(Event::Command(id));
            }
            if (code == EN_SETFOCUS && (EDIT..EDIT + 7).contains(&id))
                || code == BN_SETFOCUS
                || (code == CBN_SETFOCUS && id == DISPLAY)
            {
                shared.send(Event::Focus(l as HWND));
            }
        }
        WM_HSCROLL if l != 0 => {
            let id = GetDlgCtrlID(l as HWND);
            if (BASE..BASE + 7).contains(&id) {
                shared.send(Event::Slide(
                    (id - BASE) as usize,
                    SendMessageW(l as HWND, TBM_GETPOS, 0, 0) as i32,
                ));
            }
        }
        WM_VSCROLL if pane && l == 0 => {
            let code = (w & 65535) as i32;
            match code {
                SB_LINEUP => shared.send(Event::Scroll(-28)),
                SB_LINEDOWN => shared.send(Event::Scroll(28)),
                SB_PAGEUP => shared.send(Event::Scroll(-180)),
                SB_PAGEDOWN => shared.send(Event::Scroll(180)),
                SB_TOP => shared.send(Event::ScrollTo(0)),
                SB_BOTTOM => shared.send(Event::ScrollTo(BODY)),
                SB_THUMBTRACK | SB_THUMBPOSITION => {
                    let mut si = SCROLLINFO {
                        cbSize: size_of::<SCROLLINFO>() as u32,
                        fMask: SIF_TRACKPOS,
                        ..Default::default()
                    };
                    GetScrollInfo(hwnd, SB_VERT, &mut si);
                    shared.send(Event::ScrollTo(si.nTrackPos));
                }
                _ => {}
            }
        }
        WM_MOUSEWHEEL => shared.send(Event::Scroll(-((w >> 16) as i16 as i32) * 52 / 120)),
        WM_DROPFILES => shared.send(Event::Drop(take_drop(w))),
        WM_DPICHANGED if !pane && l != 0 => {
            shared.send(Event::Dpi((w & 0xffff) as u32, *(l as *const RECT)))
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            Rc::decrement_strong_count(ptr);
            return DefWindowProcW(hwnd, msg, w, l);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    0
}
#[derive(Clone, Copy)]
enum Page {
    All,
    Desktop,
    Cursor,
    Bar,
    Segment,
}
impl Page {
    fn visible(self, cursor: bool, custom: bool) -> bool {
        match self {
            Page::All => true,
            Page::Desktop => !cursor,
            Page::Cursor => cursor,
            Page::Bar => !cursor && !custom,
            Page::Segment => !cursor && custom,
        }
    }
}
struct Control {
    id: i32,
    hwnd: HWND,
    page: Page,
    rect: [i32; 4],
    in_pane: bool,
}
impl Control {
    fn visible(&self, cursor: bool, custom: bool) -> bool {
        self.page.visible(cursor, custom)
    }
}
pub struct Ui {
    shared: Rc<Shared>,
    hwnd: HWND,
    pane: HWND,
    picker: HWND,
    children: Vec<Control>,
    screens: Vec<Screen>,
    cursor: bool,
    scroll: i32,
    height: i32,
    dpi: u32,
    draft: Settings,
}
impl Default for Ui {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for Ui {
    fn drop(&mut self) {
        self.close();
    }
}
impl Ui {
    pub fn new() -> Self {
        Self {
            shared: Rc::new(Shared {
                events: RefCell::default(),
                view: RefCell::new(View::default()),
                suppress: Cell::new(false),
                picking: RefCell::default(),
            }),
            hwnd: null_mut(),
            pane: null_mut(),
            picker: null_mut(),
            children: vec![],
            screens: vec![],
            cursor: false,
            scroll: 0,
            height: HEIGHT,
            dpi: 96,
            draft: Settings::default(),
        }
    }
    pub fn is_open(&self) -> bool {
        !self.hwnd.is_null()
    }
    pub fn open(&mut self, settings: &Settings, screens: &[Screen]) {
        if !self.is_open() && unsafe { self.create(settings, screens, false) }.is_err() {
            self.close();
            return;
        }
        unsafe {
            let win = if self.picker.is_null() {
                self.hwnd
            } else {
                self.picker
            };
            ShowWindow(
                win,
                if IsIconic(win) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            SetForegroundWindow(win);
        }
    }
    pub fn close(&mut self) {
        unsafe {
            if !self.picker.is_null() {
                DestroyWindow(self.picker);
            }
            if !self.hwnd.is_null() {
                DestroyWindow(self.hwnd);
            }
        }
        self.picker = null_mut();
        self.hwnd = null_mut();
        self.pane = null_mut();
        self.children.clear();
        self.shared.events.borrow_mut().clear();
        *self.shared.view.borrow_mut() = View::default();
        *self.shared.picking.borrow_mut() = picker::Picker::default();
    }
    pub fn preprocess(&self, msg: &MSG) -> bool {
        if !self.is_open() {
            return false;
        }
        unsafe {
            if !self.picker.is_null() {
                return false;
            }
            if msg.hwnd != self.hwnd && IsChild(self.hwnd, msg.hwnd) == 0 {
                return false;
            }
            if msg.message == WM_KEYDOWN {
                if msg.wParam == VK_ESCAPE as usize {
                    if SendMessageW(self.control(DISPLAY), CB_GETDROPPEDSTATE, 0, 0) == 0 {
                        self.shared.send(Event::Command(CANCEL));
                        return true;
                    }
                } else if msg.wParam == VK_RETURN as usize {
                    let id = GetDlgCtrlID(msg.hwnd);
                    if (EDIT..EDIT + 7).contains(&id) {
                        self.shared.send(Event::Command(id));
                        return true;
                    }
                    if (DESK..=SAVE).contains(&id) && id != DISPLAY {
                        SendMessageW(msg.hwnd, BM_CLICK, 0, 0);
                        return true;
                    }
                }
            }
            let handled = IsDialogMessageW(self.hwnd, msg) != 0;
            if msg.message == WM_KEYDOWN && msg.wParam == VK_TAB as usize {
                self.shared.send(Event::Focus(GetFocus()));
            }
            handled
        }
    }
    pub fn screens(&mut self, screens: &[Screen]) {
        if self.screens == screens {
            return;
        }
        self.screens = screens.to_vec();
        if self.is_open() {
            unsafe {
                if !self.picker.is_null() {
                    self.finish_pick(None);
                }
                self.fill_monitors();
                self.update();
            }
        }
    }
    pub fn sync(&mut self, s: &Settings) {
        if !self.is_open() || self.draft == *s {
            return;
        }
        let changed = self.draft.mode != s.mode;
        self.draft = s.clone();
        unsafe {
            self.update();
            if changed {
                self.layout();
            }
        }
    }
    /// Syncs tray-toggled flags into the open editor draft without overwriting
    /// other unsaved draft fields or pending GIF selections.
    pub fn sync_external_toggles(
        &mut self,
        desktop_enabled: Option<bool>,
        cursor_enabled: Option<bool>,
        click_through: Option<bool>,
        topmost: Option<bool>,
    ) {
        let mut changed = false;
        if let Some(v) = desktop_enabled {
            if self.draft.desktop_enabled != v {
                self.draft.desktop_enabled = v;
                changed = true;
            }
        }
        if let Some(v) = cursor_enabled {
            if self.draft.cursor_enabled != v {
                self.draft.cursor_enabled = v;
                changed = true;
            }
        }
        if let Some(v) = click_through {
            if self.draft.click_through != v {
                self.draft.click_through = v;
                changed = true;
            }
        }
        if let Some(v) = topmost {
            if self.draft.topmost != v {
                self.draft.topmost = v;
                changed = true;
            }
        }
        if changed && self.is_open() {
            unsafe {
                self.update();
            }
        }
    }
    /// Updates only the specified role's GIF path metadata in the draft (for
    /// immediate drop/apply feedback without discarding other unsaved edits).
    pub fn sync_role_asset(&mut self, role: Role, gif_path: &str, managed_asset: &str) {
        let (path_slot, managed_slot) = match role {
            Role::Desktop => (
                &mut self.draft.gif_path,
                &mut self.draft.desktop_managed_asset,
            ),
            Role::Cursor => (
                &mut self.draft.cursor_gif_path,
                &mut self.draft.cursor_managed_asset,
            ),
        };
        if path_slot == gif_path && managed_slot == managed_asset {
            return;
        }
        *path_slot = gif_path.to_owned();
        *managed_slot = managed_asset.to_owned();
        if self.is_open() {
            unsafe {
                self.update();
            }
        }
    }
    pub fn status(&mut self, message: &str) {
        self.shared.view.borrow_mut().status = message.to_owned();
        if self.is_open() {
            unsafe {
                InvalidateRect(self.hwnd, null(), 0);
            }
        }
    }
    pub fn preview(&mut self, role: Role, width: u32, height: u32, bgra: &[u8]) {
        if width == 0
            || height == 0
            || width > 8192
            || height > 8192
            || bgra.len() != width as usize * height as usize * 4
        {
            return;
        }
        let cursor = role == Role::Cursor;
        self.shared
            .view
            .borrow_mut()
            .set_frame(cursor, width, height, bgra);
        if !self.pane.is_null() && self.cursor == cursor {
            unsafe {
                let area = draw::rect(self.dpi, [20, 8 - self.scroll, 172, 132]);
                InvalidateRect(self.pane, &area, 0);
            }
        }
    }
    pub fn capture(
        &mut self,
        settings: &Settings,
        screens: &[Screen],
        path: &Path,
    ) -> Result<(), String> {
        if self.is_open() {
            return Err("Capture requires an isolated editor".into());
        }
        if let Some(dir) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir).map_err(|e| format!("Create preview dir: {e}"))?;
        }
        let result = unsafe {
            self.create(settings, screens, true).and_then(|_| {
                self.snapshot(path)?;
                self.switch(true);
                self.snapshot(&path.with_file_name("preview-cursor.png"))
            })
        };
        self.close();
        result
    }
    fn control(&self, id: i32) -> HWND {
        self.children
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.hwnd)
            .unwrap_or(null_mut())
    }
    fn role(&self) -> Role {
        if self.cursor {
            Role::Cursor
        } else {
            Role::Desktop
        }
    }
}

impl Ui {
    unsafe fn create(
        &mut self,
        s: &Settings,
        screens: &[Screen],
        hidden: bool,
    ) -> Result<(), String> {
        self.draft = s.clone();
        self.screens = screens.to_vec();
        self.cursor = false;
        self.scroll = 0;
        let instance = GetModuleHandleW(null());
        let ic = INITCOMMONCONTROLSEX {
            dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
            dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
        };
        InitCommonControlsEx(&ic);
        let class = WNDCLASSW {
            lpfnWndProc: Some(wnd),
            hInstance: instance,
            lpszClassName: CLASS,
            hIcon: LoadIconW(instance, 1usize as _),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err("Register settings window".into());
        }
        let ptr = Rc::as_ptr(&self.shared).cast();
        self.hwnd = CreateWindowExW(
            WS_EX_ACCEPTFILES | WS_EX_CONTROLPARENT,
            CLASS,
            TITLE,
            STYLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            ptr,
        );
        if self.hwnd.is_null() {
            return Err("Create settings window".into());
        }
        self.pane = CreateWindowExW(
            WS_EX_ACCEPTFILES | WS_EX_CONTROLPARENT,
            CLASS,
            null(),
            WS_CHILD | WS_VISIBLE | WS_CLIPCHILDREN | WS_VSCROLL,
            0,
            0,
            0,
            0,
            self.hwnd,
            PANE as _,
            instance,
            ptr,
        );
        if self.pane.is_null() {
            return Err("Create settings pane".into());
        }
        DragAcceptFiles(self.hwnd, 1);
        DragAcceptFiles(self.pane, 1);
        self.fit(None, hidden);
        self.controls()?;
        self.fill_monitors();
        self.update();
        self.layout();
        self.shared.events.borrow_mut().clear();
        Ok(())
    }
    unsafe fn fit(&mut self, suggested: Option<(u32, RECT)>, hidden: bool) {
        let suggested_rect = suggested.map(|(_, r)| r);
        let monitor = if let Some(ref r) = suggested_rect {
            MonitorFromRect(r, MONITOR_DEFAULTTONEAREST)
        } else {
            MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTOPRIMARY)
        };
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut mi);
        let work = mi.rcWork;
        let dpi = suggested
            .map(|(d, _)| d)
            .unwrap_or_else(|| GetDpiForWindow(self.hwnd))
            .max(96);
        let mut border = RECT::default();
        AdjustWindowRectExForDpi(
            &mut border,
            STYLE,
            0,
            WS_EX_ACCEPTFILES | WS_EX_CONTROLPARENT,
            dpi,
        );
        let bw = border.right - border.left;
        let bh = border.bottom - border.top;
        let aw = (work.right - work.left).max(360);
        let ah = (work.bottom - work.top).max(320);
        self.dpi = if hidden {
            dpi
        } else {
            dpi.min(((aw - bw - 12) * 96 / WIDTH).max(48) as u32)
                .min(((ah - bh - 12) * 96 / 350).max(48) as u32)
        };
        self.height = if hidden {
            HEIGHT
        } else {
            dip(ah - bh - 12, self.dpi).clamp(320, HEIGHT)
        };
        let w = px(WIDTH, self.dpi) + bw;
        let h = px(self.height, self.dpi) + bh;
        let x = suggested_rect
            .map(|r| r.left)
            .unwrap_or(work.left + (aw - w) / 2)
            .clamp(work.left, (work.right - w).max(work.left));
        let y = suggested_rect
            .map(|r| r.top)
            .unwrap_or(work.top + (ah - h) / 2)
            .clamp(work.top, (work.bottom - h).max(work.top));
        SetWindowPos(
            self.hwnd,
            null_mut(),
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        let (old_fonts, font) = {
            let mut v = self.shared.view.borrow_mut();
            let old = v.fonts(self.dpi);
            (old, v.normal)
        };
        for c in &self.children {
            SendMessageW(c.hwnd, WM_SETFONT, font as usize, 1);
        }
        View::delete_fonts(old_fonts);
    }
    unsafe fn controls(&mut self) -> Result<(), String> {
        use Page::*;
        let mut add =
            |id: i32, label: &str, page: Page, r: [i32; 4], style: i32| -> Result<HWND, String> {
                let in_pane = !matches!(
                    id,
                    DESK | CURSOR | TAB_D | TAB_C | LOGIN | CANCEL | APPLY | SAVE
                );
                let parent = if in_pane { self.pane } else { self.hwnd };
                let (class, ex, style) = match id {
                    DISPLAY => (w!("COMBOBOX"), 0, CBS_DROPDOWNLIST as u32 | WS_VSCROLL),
                    EDIT..=306 => (
                        w!("EDIT"),
                        WS_EX_CLIENTEDGE,
                        ES_RIGHT as u32 | ES_AUTOHSCROLL as u32,
                    ),
                    BASE..=206 => (TRACKBAR_CLASSW, 0, TBS_NOTICKS | TBS_TOOLTIPS),
                    _ => (w!("BUTTON"), 0, style as u32 | BS_NOTIFY as u32),
                };
                let hwnd = CreateWindowExW(
                    ex,
                    class,
                    wide(label).as_ptr(),
                    WS_CHILD | WS_TABSTOP | style,
                    0,
                    0,
                    1,
                    1,
                    parent,
                    id as _,
                    GetModuleHandleW(null()),
                    null(),
                );
                if hwnd.is_null() {
                    return Err(format!("Failed to create settings control {id}"));
                }
                SendMessageW(
                    hwnd,
                    WM_SETFONT,
                    self.shared.view.borrow().normal as usize,
                    0,
                );
                self.children.push(Control {
                    id,
                    hwnd,
                    page,
                    rect: r,
                    in_pane,
                });
                Ok(hwnd)
            };
        let push = BS_OWNERDRAW;
        let check = BS_AUTOCHECKBOX;
        let radio = BS_AUTORADIOBUTTON;
        let group = radio | WS_GROUP as i32;
        add(DESK, "啟用桌面寵物", All, [330, 14, 152, 30], check)?;
        add(CURSOR, "啟用游標精靈", All, [486, 14, 146, 30], check)?;
        add(TAB_D, "桌面寵物", All, [20, 54, 128, 42], push)?;
        add(TAB_C, "游標精靈", All, [152, 54, 128, 42], push)?;
        add(PICK, "選擇 GIF…", All, [204, 44, 116, 34], push)?;
        add(RESET, "恢復內建角色", All, [332, 44, 136, 34], push)?;
        add(RIGHT, "朝右", All, [304, 84, 88, 26], group)?;
        add(LEFT, "朝左", All, [400, 84, 88, 26], radio)?;
        for (k, n) in NUMBERS.iter().enumerate() {
            let page = match k {
                0 | 1 => Desktop,
                2 => Bar,
                _ => Cursor,
            };
            let slider = add(BASE + k as i32, "", page, [152, n.y, 322, 32], 0)?;
            SendMessageW(slider, TBM_SETRANGEMIN, 0, n.low as isize);
            SendMessageW(slider, TBM_SETRANGEMAX, 1, n.high as isize);
            SendMessageW(slider, TBM_SETPAGESIZE, 0, 10);
            let edit = add(EDIT + k as i32, "", page, [488, n.y + 2, 76, 26], 0)?;
            SendMessageW(edit, EM_SETLIMITTEXT, 8, 0);
        }
        add(DISPLAY, "", Desktop, [156, 280, 452, 240], 0)?;
        add(BAR, "工作列上方", Desktop, [156, 316, 156, 28], group)?;
        add(SEGMENT, "自訂水平區間", Desktop, [324, 316, 180, 28], radio)?;
        add(
            CLIP,
            "裁切進入工作列的部分",
            Bar,
            [156, 396, 244, 28],
            check,
        )?;
        add(RANGE, "框選螢幕區間…", Segment, [156, 356, 160, 36], push)?;
        add(THROUGH, "滑鼠穿透", Desktop, [156, 452, 160, 28], check)?;
        add(ABOVE, "永遠置頂", Desktop, [324, 452, 112, 28], check)?;
        add(INSTANT, "即時跟隨", Cursor, [156, 324, 152, 28], group)?;
        add(SMOOTH, "平滑跟隨", Cursor, [324, 324, 160, 28], radio)?;
        add(FIXED, "固定朝向", Cursor, [156, 404, 152, 28], group)?;
        add(FLIP, "水平移動時翻轉", Cursor, [324, 404, 212, 28], radio)?;
        add(
            FULL,
            "全螢幕時隱藏游標精靈",
            Cursor,
            [156, 452, 300, 28],
            check,
        )?;
        add(LOGIN, "登入時啟動", All, [24, 8, 130, 28], check)?;
        add(CANCEL, "取消", All, [324, 52, 76, 36], push)?;
        add(APPLY, "套用", All, [412, 52, 88, 36], push)?;
        add(SAVE, "儲存並關閉", All, [512, 52, 120, 36], push)?;
        Ok(())
    }
    unsafe fn layout(&mut self) {
        let visible = self.height - HEAD - FOOT;
        self.scroll = self.scroll.clamp(0, (BODY - visible).max(0));
        let custom = self.draft.mode == WalkMode::CustomSegment;
        {
            let mut v = self.shared.view.borrow_mut();
            v.scroll = self.scroll;
            v.cursor = self.cursor;
            v.height = self.height;
        }
        place(self.pane, [0, HEAD, WIDTH, visible], self.dpi);
        let scroll = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_POS | SIF_RANGE | SIF_PAGE,
            nMin: 0,
            nMax: BODY - 1,
            nPage: visible as u32,
            nPos: self.scroll,
            ..Default::default()
        };
        SetScrollInfo(self.pane, SB_VERT, &scroll, 1);
        self.shared.suppress.set(true);
        for c in &self.children {
            let mut rect = c.rect;
            if c.in_pane {
                rect[1] -= self.scroll;
            } else if c.id >= LOGIN {
                rect[1] += self.height - FOOT;
            }
            if c.visible(self.cursor, custom) {
                place(c.hwnd, rect, self.dpi);
                ShowWindow(c.hwnd, SW_SHOWNA);
            } else {
                ShowWindow(c.hwnd, SW_HIDE);
            }
        }
        self.shared.suppress.set(false);
        InvalidateRect(self.hwnd, null(), 0);
        InvalidateRect(self.pane, null(), 0);
        for id in [TAB_D, TAB_C] {
            InvalidateRect(self.control(id), null(), 0);
        }
    }
    unsafe fn fill_monitors(&self) {
        let combo = self.control(DISPLAY);
        self.shared.suppress.set(true);
        SendMessageW(combo, CB_RESETCONTENT, 0, 0);
        for mon in &self.screens {
            SendMessageW(combo, CB_ADDSTRING, 0, wide(&mon.label).as_ptr() as isize);
        }
        self.shared.suppress.set(false);
    }
    unsafe fn update(&self) {
        self.shared.suppress.set(true);
        let s = &self.draft;
        let left = original(s, self.cursor) == SourceFacing::Left;
        let smooth = s.cursor_follow_mode == CursorFollowMode::Smooth;
        let flip = s.cursor_facing_mode == CursorFacingMode::FlipOnHorizontalMove;
        let custom = s.mode == WalkMode::CustomSegment;
        for (id, on) in [
            (DESK, s.desktop_enabled),
            (CURSOR, s.cursor_enabled),
            (LOGIN, s.start_with_windows),
            (LEFT, left),
            (RIGHT, !left),
            (BAR, !custom),
            (SEGMENT, custom),
            (CLIP, s.clip_at_taskbar),
            (THROUGH, s.click_through),
            (ABOVE, s.topmost),
            (INSTANT, !smooth),
            (SMOOTH, smooth),
            (FIXED, !flip),
            (FLIP, flip),
            (FULL, s.cursor_hide_on_fullscreen),
        ] {
            SendMessageW(self.control(id), BM_SETCHECK, on as usize, 0);
        }
        for (k, n) in values(s).iter().enumerate() {
            self.set_controls(k, *n);
        }
        for id in [BASE + 6, EDIT + 6] {
            EnableWindow(self.control(id), smooth as i32);
        }
        let index = self
            .screens
            .iter()
            .position(|m| m.id == s.screen_id)
            .unwrap_or(0);
        SendMessageW(self.control(DISPLAY), CB_SETCURSEL, index, 0);
        {
            let mut view = self.shared.view.borrow_mut();
            view.draft = s.clone();
            view.cursor = self.cursor;
        }
        self.shared.suppress.set(false);
        InvalidateRect(self.hwnd, null(), 0);
        InvalidateRect(self.pane, null(), 0);
    }
    unsafe fn set_controls(&self, k: usize, n: i32) {
        let prev = self.shared.suppress.replace(true);
        let slider = self.control(BASE + k as i32);
        let edit = self.control(EDIT + k as i32);
        if SendMessageW(slider, TBM_GETPOS, 0, 0) as i32 != n {
            SendMessageW(slider, TBM_SETPOS, 1, n as isize);
        }
        let value = n.to_string();
        if text(edit) != value {
            SetWindowTextW(edit, wide(&value).as_ptr());
        }
        self.shared.suppress.set(prev);
    }
    unsafe fn flush_edits(&mut self) {
        for k in 0..NUMBERS.len() {
            let edit = self.control(EDIT + k as i32);
            if !edit.is_null() {
                if let Ok(n) = text(edit).trim().parse::<i32>() {
                    set_number(&mut self.draft, k, n);
                }
                self.set_controls(k, values(&self.draft)[k]);
            }
        }
        self.draft.normalize();
        self.shared.view.borrow_mut().draft = self.draft.clone();
    }
    unsafe fn switch(&mut self, cursor: bool) {
        self.cursor = cursor;
        self.scroll = 0;
        self.update();
        self.layout();
    }
    unsafe fn pick_file(&self) -> Option<PathBuf> {
        let mut name = vec![0u16; 32768];
        let filter = wide("GIF 動畫 (*.gif)\0*.gif\0");
        let mut of = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: self.hwnd,
            lpstrFile: name.as_mut_ptr(),
            nMaxFile: name.len() as u32,
            lpstrFilter: filter.as_ptr(),
            lpstrTitle: w!("選擇 GIF 動畫"),
            Flags: OFN_FILEMUSTEXIST
                | OFN_PATHMUSTEXIST
                | OFN_NOCHANGEDIR
                | OFN_EXPLORER
                | OFN_DONTADDTORECENT,
            ..Default::default()
        };
        if GetOpenFileNameW(&mut of) == 0 {
            return None;
        }
        let len = name.iter().position(|v| *v == 0)?;
        Some(PathBuf::from(OsString::from_wide(&name[..len])))
    }
    unsafe fn change(&mut self, id: i32) {
        let checked = SendMessageW(self.control(id), BM_GETCHECK, 0, 0) != 0;
        let s = &mut self.draft;
        match id {
            DESK => s.desktop_enabled = checked,
            CURSOR => s.cursor_enabled = checked,
            LOGIN => s.start_with_windows = checked,
            LEFT | RIGHT => {
                let dir = if id == LEFT {
                    SourceFacing::Left
                } else {
                    SourceFacing::Right
                };
                if self.cursor {
                    s.cursor_original_facing = dir;
                } else {
                    s.original_facing = dir;
                }
            }
            DISPLAY => {
                let ix = SendMessageW(self.control(DISPLAY), CB_GETCURSEL, 0, 0) as usize;
                if let Some(mon) = self.screens.get(ix) {
                    let s = &mut self.draft;
                    if s.mode == WalkMode::CustomSegment {
                        picker::retarget(s, mon);
                    }
                    s.screen_id.clone_from(&mon.id);
                }
            }
            SEGMENT | BAR => {
                s.mode = if id == BAR {
                    WalkMode::Taskbar
                } else {
                    WalkMode::CustomSegment
                }
            }
            CLIP => s.clip_at_taskbar = checked,
            THROUGH => s.click_through = checked,
            ABOVE => s.topmost = checked,
            INSTANT | SMOOTH => {
                s.cursor_follow_mode = if id == INSTANT {
                    CursorFollowMode::Instant
                } else {
                    CursorFollowMode::Smooth
                }
            }
            FIXED | FLIP => {
                s.cursor_facing_mode = if id == FIXED {
                    CursorFacingMode::Fixed
                } else {
                    CursorFacingMode::FlipOnHorizontalMove
                }
            }
            FULL => s.cursor_hide_on_fullscreen = checked,
            _ => return,
        }
        self.update();
        if id == SEGMENT || id == BAR {
            self.layout();
        }
    }
    unsafe fn navigate(&mut self, hwnd: HWND) {
        if let Some(c) = self.children.iter().find(|c| c.hwnd == hwnd && c.in_pane) {
            let y = c.rect[1];
            let h = c.rect[3].min(36);
            let viewport = self.height - HEAD - FOOT;
            let new = self.scroll.min(y - 4).max(y + h + 4 - viewport).max(0);
            if new != self.scroll {
                self.scroll = new;
                self.layout();
            }
        }
    }
    pub fn poll(&mut self) -> Vec<Action> {
        let queue = std::mem::take(&mut *self.shared.events.borrow_mut());
        let mut actions = Vec::new();
        if !self.is_open() {
            return actions;
        }
        for event in queue {
            let before = self.draft.clone();
            let mut suppress_draft = false;
            unsafe {
                match event {
                    Event::Drop(path) => {
                        if let Some(p) = path.filter(|p| {
                            p.extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
                                && p.is_file()
                        }) {
                            actions.push(Action::Select(self.role(), p, true));
                        } else {
                            self.status("一次請拖入一個本機 GIF 檔案");
                        }
                    }
                    Event::Scroll(n) => {
                        self.scroll += n;
                        self.layout();
                    }
                    Event::ScrollTo(n) => {
                        self.scroll = n;
                        self.layout();
                    }
                    Event::Focus(h) => self.navigate(h),
                    Event::Dpi(dpi, r) => {
                        self.fit(Some((dpi, r)), false);
                        self.layout();
                    }
                    Event::EditText(k) => {
                        if let Ok(n) = text(self.control(EDIT + k as i32)).trim().parse::<i32>() {
                            if (NUMBERS[k].low..=NUMBERS[k].high).contains(&n) {
                                set_number(&mut self.draft, k, n);
                                let prev = self.shared.suppress.replace(true);
                                let slider = self.control(BASE + k as i32);
                                if SendMessageW(slider, TBM_GETPOS, 0, 0) as i32 != n {
                                    SendMessageW(slider, TBM_SETPOS, 1, n as isize);
                                }
                                self.shared.suppress.set(prev);
                                self.shared.view.borrow_mut().draft = self.draft.clone();
                            }
                        }
                    }
                    Event::Slide(k, n) => {
                        set_number(&mut self.draft, k, n);
                        self.set_controls(k, values(&self.draft)[k]);
                        self.shared.view.borrow_mut().draft = self.draft.clone();
                    }
                    Event::Done(range) => self.finish_pick(range),
                    Event::Command(id) => match id {
                        TAB_C | TAB_D => self.switch(id == TAB_C),
                        RANGE => self.start_pick(),
                        PICK => {
                            if let Some(path) = self.pick_file() {
                                actions.push(Action::Select(self.role(), path, false));
                            }
                        }
                        RESET => actions.push(Action::Reset(self.role())),
                        SAVE | APPLY => {
                            self.flush_edits();
                            actions.push(Action::Apply(self.draft.clone(), id == SAVE));
                            suppress_draft = true;
                        }
                        CANCEL => {
                            actions.push(Action::Cancel);
                            break;
                        }
                        EDIT..=306 => {
                            let k = (id - EDIT) as usize;
                            if let Ok(n) = text(self.control(id)).trim().parse::<i32>() {
                                set_number(&mut self.draft, k, n);
                            }
                            self.set_controls(k, values(&self.draft)[k]);
                            self.shared.view.borrow_mut().draft = self.draft.clone();
                        }
                        _ => self.change(id),
                    },
                }
            }
            if !suppress_draft && before != self.draft {
                if matches!(actions.last(), Some(Action::Draft(_))) {
                    actions.pop();
                }
                actions.push(Action::Draft(self.draft.clone()));
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn field_boundaries_are_independent() {
        let mut s = Settings::default();
        for (k, field) in NUMBERS.iter().enumerate() {
            let old = values(&s);
            set_number(&mut s, k, i32::MIN);
            assert_eq!(values(&s)[k], field.low);
            set_number(&mut s, k, i32::MAX);
            assert_eq!(values(&s)[k], field.high);
            for (i, v) in old.iter().enumerate() {
                if i != k {
                    assert_eq!(values(&s)[i], *v);
                }
            }
        }
    }
    #[test]
    fn click_through_and_role_toggles_remain_independent() {
        let s = Settings {
            desktop_enabled: false,
            cursor_enabled: false,
            click_through: false,
            cursor_original_facing: SourceFacing::Left,
            ..Settings::default()
        };
        assert_eq!(original(&s, false), SourceFacing::Right);
        assert_eq!(original(&s, true), SourceFacing::Left);
        assert!(Page::All.visible(false, true));
        assert!(!Page::Bar.visible(false, true));
        assert!(Page::Segment.visible(false, true));
        assert!(!Page::Segment.visible(true, true));
    }
    #[test]
    fn external_toggle_and_role_asset_sync_preserve_draft() {
        let mut ui = Ui::new();
        ui.draft.size_px = 188;
        ui.draft.cursor_lag_ms = 240;
        ui.sync_external_toggles(Some(false), Some(true), Some(false), None);
        assert!(!ui.draft.desktop_enabled);
        assert!(ui.draft.cursor_enabled);
        assert!(!ui.draft.click_through);
        assert!(ui.draft.topmost);
        assert_eq!(ui.draft.size_px, 188);
        assert_eq!(ui.draft.cursor_lag_ms, 240);

        let sample_path = std::env::temp_dir()
            .join("gifwalker-sample-cat.gif")
            .to_string_lossy()
            .into_owned();
        ui.sync_role_asset(Role::Cursor, &sample_path, "assets/cursor.gif");
        assert_eq!(ui.draft.cursor_gif_path, sample_path);
        assert_eq!(ui.draft.cursor_managed_asset, "assets/cursor.gif");
        assert_eq!(ui.draft.gif_path, "");
        assert_eq!(ui.draft.size_px, 188);
    }
    #[test]
    fn hidden_preview_capture_renders_both_tabs_to_png() {
        let dir = std::env::temp_dir().join(format!(
            "gifwalker-ui-preview-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let desktop_png = dir.join("preview.png");
        let cursor_png = dir.join("preview-cursor.png");
        let screens = [Screen {
            id: "\\\\.\\DISPLAY1".into(),
            label: "主螢幕 1920×1080".into(),
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        }];
        let mut ui = Ui::new();
        ui.capture(&Settings::default(), &screens, &desktop_png)
            .expect("hidden capture should succeed");
        assert!(!ui.is_open());
        let d_bytes = std::fs::read(&desktop_png).expect("desktop preview png");
        let c_bytes = std::fs::read(&cursor_png).expect("cursor preview png");
        assert!(d_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(c_bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert!(d_bytes.len() > 2048);
        assert!(c_bytes.len() > 2048);
    }
    #[test]
    fn identity_and_preview_copy_match_spec() {
        assert_eq!(TITLE_TEXT, "GifWalker · 角色設定");
        assert!(!draw::STARTUP_HINT.contains("不會變更"));
        assert!(draw::STARTUP_HINT.contains("登入"));
        assert!(draw::DESKTOP_PREVIEW_HINT.contains("即時預覽"));
        assert!(draw::DESKTOP_PREVIEW_HINT.contains("套用"));
        assert!(draw::DESKTOP_PREVIEW_HINT.contains("取消"));
        assert!(draw::CURSOR_PREVIEW_HINT.contains("即時預覽"));
        assert!(draw::CURSOR_PREVIEW_HINT.contains("套用"));
        assert!(draw::CURSOR_PREVIEW_HINT.contains("取消"));
    }
    #[test]
    fn desktop_and_cursor_edits_emit_immediate_draft() {
        let screens = [
            Screen {
                id: "\\\\.\\DISPLAY1".into(),
                label: "主螢幕 1920×1080".into(),
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
            },
            Screen {
                id: "\\\\.\\DISPLAY2".into(),
                label: "副螢幕 1920×1080".into(),
                left: 1920,
                top: 0,
                right: 3840,
                bottom: 1080,
            },
        ];
        let mut ui = Ui::new();
        unsafe {
            ui.create(&Settings::default(), &screens, true)
                .expect("hidden editor create");
        }

        // Desktop slider edit emits Action::Draft immediately.
        ui.shared.send(Event::Slide(0, 144));
        let actions = ui.poll();
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], Action::Draft(s) if s.size_px == 144));

        // Desktop speed & vertical offset sliders emit Action::Draft.
        ui.shared.send(Event::Slide(1, 210));
        let actions = ui.poll();
        assert!(
            matches!(&actions[0], Action::Draft(s) if (s.speed_px_per_sec - 210.0).abs() < 0.01)
        );
        ui.shared.send(Event::Slide(2, -32));
        let actions = ui.poll();
        assert!(matches!(&actions[0], Action::Draft(s) if s.vertical_offset_px == -32));

        // Live edit text typing emits Action::Draft for valid in-range values.
        unsafe {
            SetWindowTextW(ui.control(EDIT), wide("160").as_ptr());
        }
        let actions = ui.poll();
        assert!(matches!(actions.last(), Some(Action::Draft(s)) if s.size_px == 160));

        // Desktop mode switch to CustomSegment and monitor retarget emit Action::Draft.
        ui.shared.send(Event::Command(SEGMENT));
        let actions = ui.poll();
        assert!(matches!(&actions[0], Action::Draft(s) if s.mode == WalkMode::CustomSegment));

        unsafe {
            SendMessageW(ui.control(DISPLAY), CB_SETCURSEL, 1, 0);
        }
        ui.shared.send(Event::Command(DISPLAY));
        let actions = ui.poll();
        assert!(matches!(&actions[0], Action::Draft(s) if s.screen_id == "\\\\.\\DISPLAY2"));

        // Range selection updates draft fields cleanly.
        let before = ui.draft.clone();
        unsafe {
            ui.apply_range(picker::Range::new(
                2000,
                3200,
                900,
                "\\\\.\\DISPLAY2".into(),
            ));
        }
        assert_ne!(before, ui.draft);
        assert_eq!(ui.draft.custom_left_px, 2000);
        assert_eq!(ui.draft.custom_right_px, 3200);
        assert_eq!(ui.draft.custom_baseline_y_px, 900);

        // Cursor slider emits Action::Draft immediately.
        ui.shared.send(Event::Slide(3, 96));
        let actions = ui.poll();
        assert!(matches!(&actions[0], Action::Draft(s) if s.cursor_size_px == 96));

        // Apply flushes edits and does NOT emit a trailing Action::Draft.
        unsafe {
            ui.shared.suppress.set(true);
            SetWindowTextW(ui.control(EDIT), wide("172").as_ptr());
            ui.shared.suppress.set(false);
        }
        ui.shared.send(Event::Command(APPLY));
        let actions = ui.poll();
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], Action::Apply(s, false) if s.size_px == 172));

        ui.close();
    }
}
