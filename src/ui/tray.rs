//! Native Win32 system tray icon and context menu for GifWalker.
//!
//! # Controller Integration
//!
//! 1. Create the tray on the UI thread with [`Tray::new`] passing the initial [`TrayState`]
//!    (e.g. `TrayState::from_settings(&settings, paused)`).
//! 2. On each message-loop tick (after `DispatchMessageW`), call [`Tray::poll`] to drain
//!    queued [`Command`]s (`OpenSettings`, `ToggleDesktopEnabled`, `ToggleCursorEnabled`,
//!    `TogglePause`, `ToggleClickThrough`, `ToggleTopmost`, `Quit`).
//! 3. Whenever committed settings or paused state change (e.g. from the settings dialog or
//!    external sync), call [`Tray::update`] (or [`Tray::update_toggles`] / [`Tray::update_paused`])
//!    so the next context menu reflects current checkmarks and enabled items.
//! 4. Use [`Tray::notify`] for non-blocking balloon notifications (title `"GifWalker"`).
//! 5. Dropping [`Tray`] removes the shell icon (`NIM_DELETE`), destroys the hidden message
//!    window, and releases any owned icon handle.
//!
//! The tray uses a hidden top-level window (not `HWND_MESSAGE`) so Windows delivers
//! `TaskbarCreated` broadcasts after `explorer.exe` restarts and the icon is re-added
//! automatically.

use crate::profile::Settings;
use std::{
    cell::{Cell, RefCell},
    ptr::{null, null_mut},
    rc::Rc,
};
use windows_sys::{
    core::w,
    Win32::{
        Foundation::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Shell::{
                Shell_NotifyIconW, NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO,
                NIIF_WARNING, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
            },
            WindowsAndMessaging::*,
        },
    },
};

const TRAY_CLASS: *const u16 = w!("GifWalker.Tray");
const TRAY_WINDOW_TITLE: *const u16 = w!("GifWalker Tray");
const TRAY_TIP: &str = "GifWalker 桌面寵物與游標精靈";
const TRAY_NOTIFY_TITLE: &str = "GifWalker";
const TRAY_ICON_ID: u32 = 0x4757; // "GW"
const TRAY_QUIT_LABEL: &str = "結束 GifWalker";

const WM_TRAY: u32 = WM_APP + 1;

const ID_OPEN: u32 = 1001;
const ID_DESKTOP: u32 = 1002;
const ID_CURSOR: u32 = 1003;
const ID_PAUSE: u32 = 1004;
const ID_CLICK_THROUGH: u32 = 1005;
const ID_TOPMOST: u32 = 1006;
const ID_QUIT: u32 = 1007;

/// Commands emitted by user interaction with the system tray icon or context menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    OpenSettings,
    ToggleDesktopEnabled(bool),
    ToggleCursorEnabled(bool),
    TogglePause(bool),
    ToggleClickThrough(bool),
    ToggleTopmost(bool),
    Quit,
}

/// Snapshot of tray menu checkmarks and enabled state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrayState {
    pub desktop_enabled: bool,
    pub cursor_enabled: bool,
    pub paused: bool,
    pub click_through: bool,
    pub topmost: bool,
}

impl Default for TrayState {
    fn default() -> Self {
        Self::from_settings(&Settings::default(), false)
    }
}

impl TrayState {
    pub fn from_settings(settings: &Settings, paused: bool) -> Self {
        Self {
            desktop_enabled: settings.desktop_enabled,
            cursor_enabled: settings.cursor_enabled,
            paused,
            click_through: settings.click_through,
            topmost: settings.topmost,
        }
    }
}

struct TrayShared {
    state: Cell<TrayState>,
    commands: RefCell<Vec<Command>>,
    taskbar_created: u32,
    icon: Cell<HICON>,
    shell_registered: Cell<bool>,
    menu_open: Cell<bool>,
    readd_count: Cell<u32>,
}

impl TrayShared {
    fn push(&self, cmd: Command) {
        if let Ok(mut queue) = self.commands.try_borrow_mut() {
            queue.push(cmd);
        }
    }
}

fn copy_wide_trunc(dst: &mut [u16], src: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let limit = dst.len() - 1;
    for (slot, unit) in dst[..limit].iter_mut().zip(src.encode_utf16()) {
        *slot = unit;
    }
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn base_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    }
}

unsafe fn add_notify_icon(hwnd: HWND, icon: HICON) -> bool {
    let mut nid = base_nid(hwnd);
    nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = icon;
    copy_wide_trunc(&mut nid.szTip, TRAY_TIP);
    Shell_NotifyIconW(NIM_ADD, &nid) != 0
}

unsafe fn remove_notify_icon(hwnd: HWND) {
    let nid = base_nid(hwnd);
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MenuItemSpec {
    id: u32,
    label: &'static str,
    checked: bool,
    enabled: bool,
    default_item: bool,
}

fn menu_specs(state: TrayState) -> [Option<MenuItemSpec>; 10] {
    [
        Some(MenuItemSpec {
            id: ID_OPEN,
            label: "開啟設定",
            checked: false,
            enabled: true,
            default_item: true,
        }),
        None,
        Some(MenuItemSpec {
            id: ID_DESKTOP,
            label: "啟用桌面寵物",
            checked: state.desktop_enabled,
            enabled: true,
            default_item: false,
        }),
        Some(MenuItemSpec {
            id: ID_CURSOR,
            label: "啟用游標精靈",
            checked: state.cursor_enabled,
            enabled: true,
            default_item: false,
        }),
        None,
        Some(MenuItemSpec {
            id: ID_PAUSE,
            label: if state.paused {
                "繼續桌面移動"
            } else {
                "暫停桌面移動"
            },
            checked: state.paused,
            enabled: state.desktop_enabled,
            default_item: false,
        }),
        Some(MenuItemSpec {
            id: ID_CLICK_THROUGH,
            label: "桌面點擊穿透",
            checked: state.click_through,
            enabled: true,
            default_item: false,
        }),
        Some(MenuItemSpec {
            id: ID_TOPMOST,
            label: "桌面永遠置頂",
            checked: state.topmost,
            enabled: true,
            default_item: false,
        }),
        None,
        Some(MenuItemSpec {
            id: ID_QUIT,
            label: TRAY_QUIT_LABEL,
            checked: false,
            enabled: true,
            default_item: false,
        }),
    ]
}

unsafe fn build_menu(state: TrayState) -> HMENU {
    let menu = CreatePopupMenu();
    if menu.is_null() {
        return null_mut();
    }
    for entry in menu_specs(state) {
        match entry {
            None => {
                AppendMenuW(menu, MF_SEPARATOR, 0, null());
            }
            Some(item) => {
                let mut flags = MF_STRING;
                if item.checked {
                    flags |= MF_CHECKED;
                }
                if !item.enabled {
                    flags |= MF_GRAYED;
                }
                let text = wide_z(item.label);
                AppendMenuW(menu, flags, item.id as usize, text.as_ptr());
                if item.default_item {
                    SetMenuDefaultItem(menu, item.id, 0);
                }
            }
        }
    }
    menu
}

fn apply_menu_command(state: &mut TrayState, cmd_id: u32) -> Option<Command> {
    match cmd_id {
        ID_OPEN => Some(Command::OpenSettings),
        ID_DESKTOP => {
            state.desktop_enabled = !state.desktop_enabled;
            Some(Command::ToggleDesktopEnabled(state.desktop_enabled))
        }
        ID_CURSOR => {
            state.cursor_enabled = !state.cursor_enabled;
            Some(Command::ToggleCursorEnabled(state.cursor_enabled))
        }
        ID_PAUSE => {
            if !state.desktop_enabled {
                return None;
            }
            state.paused = !state.paused;
            Some(Command::TogglePause(state.paused))
        }
        ID_CLICK_THROUGH => {
            state.click_through = !state.click_through;
            Some(Command::ToggleClickThrough(state.click_through))
        }
        ID_TOPMOST => {
            state.topmost = !state.topmost;
            Some(Command::ToggleTopmost(state.topmost))
        }
        ID_QUIT => Some(Command::Quit),
        _ => None,
    }
}

unsafe fn show_context_menu(hwnd: HWND, shared: &TrayShared) {
    if shared.menu_open.replace(true) {
        return;
    }
    let menu = build_menu(shared.state.get());
    if !menu.is_null() {
        let mut pt = POINT::default();
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        let selected = TrackPopupMenuEx(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            hwnd,
            null(),
        ) as u32;
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        if selected != 0 {
            let mut next = shared.state.get();
            if let Some(cmd) = apply_menu_command(&mut next, selected) {
                shared.state.set(next);
                shared.push(cmd);
            }
        }
    }
    shared.menu_open.set(false);
}

unsafe extern "system" fn tray_wnd(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let create = &*(l as *const CREATESTRUCTW);
        let ptr = create.lpCreateParams as *const TrayShared;
        if !ptr.is_null() {
            Rc::increment_strong_count(ptr);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        }
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayShared;
    let Some(shared) = ptr.as_ref() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    if msg == WM_NCDESTROY {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        Rc::decrement_strong_count(ptr);
        return DefWindowProcW(hwnd, msg, w, l);
    }
    if shared.taskbar_created != 0 && msg == shared.taskbar_created {
        shared
            .readd_count
            .set(shared.readd_count.get().wrapping_add(1));
        if shared.shell_registered.get() {
            let icon = shared.icon.get();
            if !icon.is_null() {
                add_notify_icon(hwnd, icon);
            }
        }
        return 0;
    }
    if msg == WM_TRAY {
        let event = (l & 0xffff) as u32;
        match event {
            WM_LBUTTONDBLCLK => shared.push(Command::OpenSettings),
            WM_RBUTTONUP | WM_CONTEXTMENU => show_context_menu(hwnd, shared),
            _ => {}
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
}

/// Native Win32 system tray controller for GifWalker.
pub struct Tray {
    shared: Rc<TrayShared>,
    hwnd: HWND,
    icon: HICON,
    owns_icon: bool,
}

impl Tray {
    /// Creates the hidden tray window and registers the system tray icon.
    pub fn new(state: TrayState) -> Result<Self, String> {
        unsafe { Self::create(state, true) }
    }

    unsafe fn create(state: TrayState, register_shell_icon: bool) -> Result<Self, String> {
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd),
            hInstance: instance,
            lpszClassName: TRAY_CLASS,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err("Register tray window class failed".into());
        }

        let embedded = LoadIconW(instance, 1usize as _);
        let (icon, owns_icon) = if !embedded.is_null() {
            (embedded, true)
        } else {
            (LoadIconW(null_mut(), IDI_APPLICATION), false)
        };

        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        let shared = Rc::new(TrayShared {
            state: Cell::new(state),
            commands: RefCell::new(Vec::new()),
            taskbar_created,
            icon: Cell::new(icon),
            shell_registered: Cell::new(false),
            menu_open: Cell::new(false),
            readd_count: Cell::new(0),
        });

        // Must be a hidden top-level window (not HWND_MESSAGE) to receive TaskbarCreated.
        let hwnd = CreateWindowExW(
            0,
            TRAY_CLASS,
            TRAY_WINDOW_TITLE,
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            Rc::as_ptr(&shared).cast(),
        );
        if hwnd.is_null() {
            if owns_icon && !icon.is_null() {
                DestroyIcon(icon);
            }
            return Err("Create tray window failed".into());
        }

        if register_shell_icon {
            if !add_notify_icon(hwnd, icon) {
                DestroyWindow(hwnd);
                if owns_icon && !icon.is_null() {
                    DestroyIcon(icon);
                }
                return Err("Register shell tray icon failed".into());
            }
            shared.shell_registered.set(true);
        }

        Ok(Self {
            shared,
            hwnd,
            icon,
            owns_icon,
        })
    }

    /// Drains pending tray commands generated since the last poll.
    pub fn poll(&mut self) -> Vec<Command> {
        std::mem::take(&mut *self.shared.commands.borrow_mut())
    }

    /// Returns the current tray menu state.
    pub fn state(&self) -> TrayState {
        self.shared.state.get()
    }

    /// Replaces the full tray checkmark and pause state.
    pub fn update(&mut self, state: TrayState) {
        self.shared.state.set(state);
    }

    /// Updates only the four persisted toggle checkmarks, keeping pause state intact.
    pub fn update_toggles(
        &mut self,
        desktop_enabled: bool,
        cursor_enabled: bool,
        click_through: bool,
        topmost: bool,
    ) {
        let mut s = self.shared.state.get();
        s.desktop_enabled = desktop_enabled;
        s.cursor_enabled = cursor_enabled;
        s.click_through = click_through;
        s.topmost = topmost;
        self.shared.state.set(s);
    }

    /// Updates only the desktop-pause checkmark and menu label.
    pub fn update_paused(&mut self, paused: bool) {
        let mut s = self.shared.state.get();
        s.paused = paused;
        self.shared.state.set(s);
    }

    /// Shows a non-blocking tray balloon notification. Shell failures are ignored.
    pub fn notify(&self, message: &str, is_error: bool) {
        let trimmed = message.trim();
        if trimmed.is_empty() || self.hwnd.is_null() || !self.shared.shell_registered.get() {
            return;
        }
        unsafe {
            let mut nid = base_nid(self.hwnd);
            nid.uFlags = NIF_INFO;
            nid.dwInfoFlags = if is_error { NIIF_WARNING } else { NIIF_INFO };
            copy_wide_trunc(&mut nid.szInfoTitle, TRAY_NOTIFY_TITLE);
            copy_wide_trunc(&mut nid.szInfo, trimmed);
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe {
            if !self.hwnd.is_null() {
                if self.shared.shell_registered.replace(false) {
                    remove_notify_icon(self.hwnd);
                }
                DestroyWindow(self.hwnd);
                self.hwnd = null_mut();
            }
            if self.owns_icon && !self.icon.is_null() {
                DestroyIcon(self.icon);
                self.icon = null_mut();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_identity_and_menu_items_match_spec() {
        assert_eq!(TRAY_TIP, "GifWalker 桌面寵物與游標精靈");
        assert_eq!(TRAY_NOTIFY_TITLE, "GifWalker");

        let s = TrayState {
            desktop_enabled: true,
            cursor_enabled: false,
            paused: false,
            click_through: true,
            topmost: true,
        };
        let specs = menu_specs(s);
        let items: Vec<_> = specs.into_iter().flatten().collect();
        assert_eq!(items.len(), 7);
        assert!(items[0].default_item);
        assert_eq!(items[0].label, "開啟設定");
        assert!(items[1].checked);
        assert!(!items[2].checked);
        assert_eq!(items[3].label, "暫停桌面移動");
        assert!(items[3].enabled);
        assert!(!items[3].checked);
        assert!(items[4].checked);
        assert!(items[5].checked);
        assert_eq!(items[6].label, "結束 GifWalker");

        let paused_disabled = TrayState {
            desktop_enabled: false,
            paused: true,
            ..s
        };
        let pause_item = menu_specs(paused_disabled)[5].unwrap();
        assert_eq!(pause_item.label, "繼續桌面移動");
        assert!(pause_item.checked);
        assert!(!pause_item.enabled);
    }

    #[test]
    fn menu_commands_update_state_and_guard_disabled_pause() {
        let mut s = TrayState::default();
        assert_eq!(
            apply_menu_command(&mut s, ID_OPEN),
            Some(Command::OpenSettings)
        );
        assert_eq!(
            apply_menu_command(&mut s, ID_PAUSE),
            Some(Command::TogglePause(true))
        );
        assert!(s.paused);
        assert_eq!(
            apply_menu_command(&mut s, ID_DESKTOP),
            Some(Command::ToggleDesktopEnabled(false))
        );
        assert!(!s.desktop_enabled);
        // Pause cannot be toggled while desktop pet is disabled.
        assert_eq!(apply_menu_command(&mut s, ID_PAUSE), None);
        assert_eq!(
            apply_menu_command(&mut s, ID_CURSOR),
            Some(Command::ToggleCursorEnabled(true))
        );
        assert_eq!(
            apply_menu_command(&mut s, ID_CLICK_THROUGH),
            Some(Command::ToggleClickThrough(false))
        );
        assert_eq!(
            apply_menu_command(&mut s, ID_TOPMOST),
            Some(Command::ToggleTopmost(false))
        );
        assert_eq!(apply_menu_command(&mut s, ID_QUIT), Some(Command::Quit));
    }

    #[test]
    fn hidden_tray_window_handles_double_click_and_explorer_restart() {
        let mut tray = unsafe { Tray::create(TrayState::default(), false) }.unwrap();
        unsafe {
            // Double-click emits OpenSettings.
            SendMessageW(tray.hwnd, WM_TRAY, 0, WM_LBUTTONDBLCLK as isize);
            // Simulated Explorer restart broadcast increments readd counter cleanly.
            let tc = tray.shared.taskbar_created;
            assert_ne!(tc, 0);
            SendMessageW(tray.hwnd, tc, 0, 0);
            assert_eq!(tray.shared.readd_count.get(), 1);
            // Popup menu builds cleanly with current checkmarks.
            let menu = build_menu(tray.state());
            assert!(!menu.is_null());
            DestroyMenu(menu);
        }
        assert_eq!(tray.poll(), vec![Command::OpenSettings]);
        assert!(tray.poll().is_empty());

        tray.update_toggles(false, true, false, false);
        tray.update_paused(true);
        assert_eq!(
            tray.state(),
            TrayState {
                desktop_enabled: false,
                cursor_enabled: true,
                paused: true,
                click_through: false,
                topmost: false,
            }
        );
        drop(tray);
    }

    #[test]
    fn wide_truncation_always_null_terminates() {
        let mut buf = [0xFFFFu16; 4];
        copy_wide_trunc(&mut buf, "abcdef");
        assert_eq!(buf, [b'a' as u16, b'b' as u16, b'c' as u16, 0]);
    }
}
