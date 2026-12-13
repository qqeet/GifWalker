//! Physical, signed screen coordinates; the monitor under the first press owns the range.
use super::*;

#[derive(Default)]
pub(super) struct Picker {
    screens: Vec<Screen>,
    start: Option<POINT>,
    end_x: i32,
    too_short: bool,
    finished: bool,
}
const PICKER_CLASS: *const u16 = w!("GifWalker.Selection");

pub(super) struct Range {
    left: i32,
    right: i32,
    y: i32,
    id: String,
}
#[cfg(test)]
impl Range {
    pub(super) fn new(left: i32, right: i32, y: i32, id: String) -> Self {
        Self { left, right, y, id }
    }
}

fn selection(screens: &[Screen], p: POINT, end: i32) -> Option<Range> {
    let mon = screens
        .iter()
        .find(|m| (m.left..m.right).contains(&p.x) && (m.top..m.bottom).contains(&p.y))?;
    let end = end.clamp(mon.left, mon.right);
    Some(Range {
        left: p.x.min(end),
        right: p.x.max(end),
        y: p.y,
        id: mon.id.clone(),
    })
}
pub(super) fn retarget(s: &mut Settings, m: &Screen) {
    let l = s.custom_left_px.max(m.left);
    let r = s.custom_right_px.min(m.right);
    if r.saturating_sub(l) < 48 {
        let pad = ((m.right - m.left) / 10).min(40);
        s.custom_left_px = m.left + pad;
        s.custom_right_px = m.right - pad;
    } else {
        s.custom_left_px = l;
        s.custom_right_px = r;
    }
    if !(m.top..=m.bottom).contains(&s.custom_baseline_y_px) {
        s.custom_baseline_y_px = m.bottom - 48;
    }
}
unsafe fn paint(hwnd: HWND, dc: HDC, shared: &Shared) {
    let mut win = RECT::default();
    GetWindowRect(hwnd, &mut win);
    let area = client(hwnd);
    draw::fill(dc, &area, 0x24180e);
    let Ok(state) = shared.picking.try_borrow() else {
        return;
    };
    let Ok(fonts) = shared.view.try_borrow() else {
        return;
    };
    let dpi = fonts.dpi.max(96);
    let hint = if state.too_short {
        "請拖曳至少 48 px    ·    Esc 或按右鍵取消"
    } else {
        "按住左鍵水平拖曳選取區間    ·    Esc 或按右鍵取消"
    };
    for m in &state.screens {
        let center = (m.left + m.right) / 2 - win.left;
        let half = px(236, dpi).min((m.right - m.left) / 2);
        let r = RECT {
            left: center - half,
            top: m.top - win.top + px(24, dpi),
            right: center + half,
            bottom: m.top - win.top + px(76, dpi),
        };
        draw::fill(dc, &r, 0x000000);
        draw::label(dc, fonts.normal, 0xffffff, r, hint, DT_CENTER);
    }
    if let Some(range) = state
        .start
        .and_then(|p| selection(&state.screens, p, state.end_x))
    {
        let left = range.left - win.left;
        let right = range.right - win.left;
        let top = range.y - win.top;
        let cap = px(12, dpi);
        let thick = px(2, dpi).max(1);
        draw::fill(
            dc,
            &RECT {
                left,
                top: top - thick,
                right,
                bottom: top + thick,
            },
            0xdff773,
        );
        for x in [left, right] {
            draw::fill(
                dc,
                &RECT {
                    left: x - thick,
                    top: top - cap,
                    right: x + thick,
                    bottom: top + cap,
                },
                0xdff773,
            );
        }
        let half = px(192, dpi).min(area.right / 2);
        let center = ((left + right) / 2).clamp(half, area.right - half);
        let y = if top > px(70, dpi) {
            top - px(62, dpi)
        } else {
            top + px(18, dpi)
        };
        let r = RECT {
            left: center - half,
            top: y,
            right: center + half,
            bottom: y + px(40, dpi),
        };
        draw::fill(dc, &r, 0);
        draw::label(
            dc,
            fonts.normal,
            0xffffff,
            r,
            &format!(
                "X {} – {}    寬 {} px    基準 Y {}",
                range.left,
                range.right,
                right - left,
                range.y
            ),
            DT_CENTER,
        );
    }
}
unsafe fn finish(shared: &Shared, result: Option<Range>) {
    let should_send = if let Ok(mut state) = shared.picking.try_borrow_mut() {
        if !state.finished {
            state.finished = true;
            true
        } else {
            false
        }
    } else {
        false
    };
    if should_send {
        shared.send(Event::Done(result));
    }
}
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        let c = &*(l as *const CREATESTRUCTW);
        let ptr = c.lpCreateParams as *const Shared;
        if !ptr.is_null() {
            Rc::increment_strong_count(ptr);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr as isize);
        }
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
    let Some(shared) = ptr.as_ref() else {
        return DefWindowProcW(hwnd, msg, w, l);
    };
    match msg {
        WM_CLOSE | WM_RBUTTONDOWN | WM_CANCELMODE => finish(shared, None),
        WM_KEYDOWN if w == VK_ESCAPE as usize => finish(shared, None),
        WM_ACTIVATE if w & 65535 == WA_INACTIVE as usize => finish(shared, None),
        WM_CAPTURECHANGED => {
            let active = shared.picking.try_borrow().is_ok_and(|s| s.start.is_some());
            if active {
                finish(shared, None);
            }
        }
        WM_LBUTTONDOWN => {
            let mut p = POINT::default();
            if GetCursorPos(&mut p) != 0 {
                SetCapture(hwnd);
                if let Ok(mut s) = shared.picking.try_borrow_mut() {
                    s.start = Some(p);
                    s.end_x = p.x;
                    s.too_short = false;
                }
            }
            InvalidateRect(hwnd, null(), 0);
        }
        WM_MOUSEMOVE => {
            let active = shared.picking.try_borrow().is_ok_and(|s| s.start.is_some());
            if active {
                let mut p = POINT::default();
                if GetCursorPos(&mut p) != 0 {
                    let changed = if let Ok(mut s) = shared.picking.try_borrow_mut() {
                        if s.end_x != p.x {
                            s.end_x = p.x;
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    if changed {
                        InvalidateRect(hwnd, null(), 0);
                    }
                }
            }
        }
        WM_LBUTTONUP => {
            let mut p = POINT::default();
            let range = if let Ok(mut s) = shared.picking.try_borrow_mut() {
                if GetCursorPos(&mut p) != 0 {
                    s.end_x = p.x;
                }
                s.start
                    .take()
                    .and_then(|pt| selection(&s.screens, pt, s.end_x))
            } else {
                None
            };
            ReleaseCapture();
            if range.as_ref().is_some_and(|r| r.right - r.left >= 48) {
                finish(shared, range);
            } else {
                if let Ok(mut s) = shared.picking.try_borrow_mut() {
                    s.too_short = true;
                }
                InvalidateRect(hwnd, null(), 0);
            }
        }
        WM_ERASEBKGND => return 1,
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, dc, shared);
            EndPaint(hwnd, &ps);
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
impl Ui {
    pub(super) unsafe fn start_pick(&mut self) {
        if !self.picker.is_null() || self.screens.is_empty() {
            return;
        }
        let class = PICKER_CLASS;
        let instance = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            hInstance: instance,
            lpfnWndProc: Some(proc),
            lpszClassName: class,
            hCursor: LoadCursorW(null_mut(), IDC_CROSS),
            ..Default::default()
        };
        RegisterClassW(&wc);
        *self.shared.picking.borrow_mut() = Picker {
            screens: self.screens.clone(),
            ..Default::default()
        };
        self.picker = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED,
            class,
            w!("選取水平區間"),
            WS_POPUP,
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
            null_mut(),
            null_mut(),
            instance,
            Rc::as_ptr(&self.shared).cast(),
        );
        if self.picker.is_null() || SetLayeredWindowAttributes(self.picker, 0, 150, LWA_ALPHA) == 0
        {
            if !self.picker.is_null() {
                DestroyWindow(self.picker);
                self.picker = null_mut();
            }
            self.status("無法開啟區間選取工具");
            return;
        }
        ShowWindow(self.hwnd, SW_HIDE);
        ShowWindow(self.picker, SW_SHOW);
        SetForegroundWindow(self.picker);
        SetFocus(self.picker);
    }
    pub(super) unsafe fn apply_range(&mut self, r: Range) {
        self.draft.mode = WalkMode::CustomSegment;
        self.draft.custom_left_px = r.left;
        self.draft.custom_right_px = r.right;
        self.draft.custom_baseline_y_px = r.y;
        self.draft.screen_id = r.id;
        self.update();
        self.status("已選取水平區間（即時預覽中），按「套用」後儲存");
    }
    pub(super) unsafe fn finish_pick(&mut self, selected: Option<Range>) {
        if self.picker.is_null() {
            return;
        }
        self.shared.picking.borrow_mut().finished = true;
        DestroyWindow(self.picker);
        self.picker = null_mut();
        if let Some(r) = selected {
            self.apply_range(r);
        }
        ShowWindow(self.hwnd, SW_SHOW);
        SetForegroundWindow(self.hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reverse_drag_stays_on_negative_origin_display() {
        let screens = [Screen {
            id: "secondary".into(),
            label: "".into(),
            left: -1920,
            top: -480,
            right: 0,
            bottom: 600,
        }];
        let r = selection(&screens, POINT { x: -40, y: -300 }, -2600).unwrap();
        assert_eq!((r.left, r.right, r.y), (-1920, -40, -300));
        let r = selection(&screens, POINT { x: -180, y: 0 }, 2000).unwrap();
        assert_eq!((r.left, r.right), (-180, 0));
        assert!(selection(&screens, POINT { x: 0, y: 0 }, 100).is_none());
    }
    #[test]
    fn monitor_switch_recovers_unreachable_range() {
        let mut draft = Settings::default();
        let screen = Screen {
            id: "top".into(),
            label: "".into(),
            left: -1920,
            top: -1080,
            right: 0,
            bottom: 0,
        };
        retarget(&mut draft, &screen);
        assert!(draft.custom_left_px < draft.custom_right_px && draft.custom_right_px <= 0);
        assert!(draft.custom_baseline_y_px <= 0);
    }
}
