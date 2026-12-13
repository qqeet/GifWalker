use super::*;
use windows_sys::core::GUID;
use windows_sys::Win32::Graphics::GdiPlus::{
    GdipCreateBitmapFromScan0, GdipDisposeImage, GdipSaveImageToFile, GdiplusShutdown,
    GdiplusStartup, GdiplusStartupInput,
};

const fn rgb(hex: u32) -> u32 {
    hex.swap_bytes() >> 8
}
pub(super) const INK: u32 = rgb(0x172b33);
const MUTED: u32 = rgb(0x485f67);
const LIGHT: u32 = rgb(0xe1e9eb);
const ACCENT: u32 = rgb(0x036b63);
const WHITE: u32 = 0xffffff;

pub(super) const STARTUP_HINT: &str = "勾選並套用後，登入 Windows 時會自動啟動";

pub(super) const DESKTOP_PREVIEW_HINT: &str =
    "調整設定會即時預覽，按「套用」或「儲存並關閉」才儲存，取消會還原";
pub(super) const CURSOR_PREVIEW_HINT: &str =
    "偏移以游標尖端為準（正值向右、向下）；調整會即時預覽，套用才儲存、取消會還原";
pub(super) fn rect(dpi: u32, [x, y, w, h]: [i32; 4]) -> RECT {
    RECT {
        left: px(x, dpi),
        top: px(y, dpi),
        right: px(x + w, dpi),
        bottom: px(y + h, dpi),
    }
}
pub(super) unsafe fn fill(dc: HDC, r: &RECT, color: u32) {
    let brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(dc, color);
    FillRect(dc, r, brush);
}
pub(super) unsafe fn label(dc: HDC, font: HFONT, color: u32, mut r: RECT, text: &str, align: u32) {
    let old = SelectObject(dc, font);
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    DrawTextW(
        dc,
        wide(text).as_ptr(),
        -1,
        &mut r,
        align | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
    );
    SelectObject(dc, old);
}
unsafe fn font(dpi: u32, height: i32, weight: u32) -> HFONT {
    CreateFontW(
        -px(height, dpi),
        0,
        0,
        0,
        weight as i32,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        0,
        0,
        CLEARTYPE_QUALITY as u32,
        0,
        w!("Microsoft JhengHei UI"),
    )
}
#[derive(Default)]
pub(super) struct View {
    pub(super) dpi: u32,
    pub normal: HFONT,
    strong: HFONT,
    heading: HFONT,
    small: HFONT,
    pub height: i32,
    pub scroll: i32,
    pub cursor: bool,
    pub draft: Settings,
    pub status: String,
    pictures: [Option<Dib>; 2],
}
impl Drop for View {
    fn drop(&mut self) {
        unsafe {
            self.clear_fonts();
        }
    }
}
impl View {
    pub(super) unsafe fn delete_fonts(fonts: [HFONT; 4]) {
        for f in fonts {
            if !f.is_null() {
                DeleteObject(f);
            }
        }
    }
    unsafe fn clear_fonts(&mut self) {
        Self::delete_fonts([self.normal, self.strong, self.heading, self.small]);
        self.normal = null_mut();
        self.strong = null_mut();
        self.heading = null_mut();
        self.small = null_mut();
    }
    pub unsafe fn fonts(&mut self, dpi: u32) -> [HFONT; 4] {
        if self.dpi == dpi {
            return [null_mut(); 4];
        }
        let old = [self.normal, self.strong, self.heading, self.small];
        self.normal = font(dpi, 15, FW_NORMAL);
        self.strong = font(dpi, 16, FW_SEMIBOLD);
        self.heading = font(dpi, 23, FW_SEMIBOLD);
        self.small = font(dpi, 13, FW_NORMAL);
        self.dpi = dpi;
        old
    }
    pub fn set_frame(&mut self, cursor: bool, w: u32, h: u32, bgra: &[u8]) {
        let slot = &mut self.pictures[cursor as usize];
        if slot
            .as_ref()
            .is_none_or(|p| p.w != w as i32 || p.h != h as i32)
        {
            *slot = unsafe { Dib::new(w as i32, h as i32).ok() };
        }
        if let Some(frame) = slot {
            unsafe {
                GdiFlush();
                std::ptr::copy_nonoverlapping(bgra.as_ptr(), frame.bits, bgra.len());
            }
        }
    }
    pub unsafe fn button(&self, items: &DRAWITEMSTRUCT) {
        let id = items.CtlID as i32;
        let dc = items.hDC;
        let mut r = items.rcItem;
        let tab = id == TAB_C || id == TAB_D;
        let active = if tab {
            self.cursor == (id == TAB_C)
        } else {
            id == SAVE
        };
        let pressed = items.itemState & ODS_SELECTED != 0;
        fill(dc, &r, WHITE);
        let color = if tab {
            if active || pressed {
                let b = RECT {
                    top: r.bottom - px(3, self.dpi),
                    ..r
                };
                fill(dc, &b, ACCENT);
                ACCENT
            } else {
                MUTED
            }
        } else {
            let brush = GetStockObject(DC_BRUSH);
            let pen = GetStockObject(DC_PEN);
            let old_b = SelectObject(dc, brush);
            let old_p = SelectObject(dc, pen);
            let bg = match (active, pressed) {
                (true, true) => rgb(0x004942),
                (true, false) => ACCENT,
                (false, true) => rgb(0xe6efef),
                _ => WHITE,
            };
            SetDCBrushColor(dc, bg);
            SetDCPenColor(dc, if active { bg } else { rgb(0xb7c7ca) });
            let radius = px(12, self.dpi);
            RoundRect(dc, r.left, r.top, r.right, r.bottom, radius, radius);
            SelectObject(dc, old_p);
            SelectObject(dc, old_b);
            if active {
                WHITE
            } else {
                INK
            }
        };
        label(
            dc,
            if tab || active {
                self.strong
            } else {
                self.normal
            },
            color,
            r,
            &text(items.hwndItem),
            DT_CENTER,
        );
        if items.itemState & ODS_FOCUS != 0 && items.itemState & ODS_NOFOCUSRECT == 0 {
            let pad = px(4, self.dpi);
            InflateRect(&mut r, -pad, -pad);
            DrawFocusRect(dc, &r);
        }
    }
    pub unsafe fn paint(&self, dc: HDC, hwnd: HWND, pane: bool) {
        let area = client(hwnd);
        if self.dpi == 0 || area.right <= 0 || area.bottom <= 0 {
            return;
        }
        // Only buffer the dirty area, normally a small preview tile.
        let mut clip = RECT::default();
        GetClipBox(dc, &mut clip);
        let (w, h) = (clip.right - clip.left, clip.bottom - clip.top);
        if w <= 0 || h <= 0 {
            return;
        }
        let buf = CreateCompatibleDC(dc);
        let bitmap = CreateCompatibleBitmap(dc, w, h);
        if !buf.is_null() && !bitmap.is_null() {
            let old = SelectObject(buf, bitmap);
            SetViewportOrgEx(buf, -clip.left, -clip.top, null_mut());
            self.content(buf, area, pane);
            BitBlt(
                dc, clip.left, clip.top, w, h, buf, clip.left, clip.top, SRCCOPY,
            );
            SelectObject(buf, old);
        }
        if !bitmap.is_null() {
            DeleteObject(bitmap);
        }
        if !buf.is_null() {
            DeleteDC(buf);
        }
    }
    unsafe fn content(&self, dc: HDC, area: RECT, pane: bool) {
        fill(dc, &area, WHITE);
        let d = self.dpi;
        let s = &self.draft;
        if !pane {
            let foot = self.height - FOOT;
            label(
                dc,
                self.heading,
                INK,
                rect(d, [24, 8, 248, 40]),
                "GifWalker",
                0,
            );
            fill(dc, &rect(d, [0, HEAD - 1, WIDTH, 1]), LIGHT);
            fill(dc, &rect(d, [0, foot, WIDTH, 1]), LIGHT);
            label(
                dc,
                self.small,
                MUTED,
                rect(d, [160, foot + 8, 472, 28]),
                STARTUP_HINT,
                0,
            );
            let message = if self.status.is_empty() {
                if !s.desktop_enabled && !s.cursor_enabled {
                    "兩個角色已關閉，仍可從系統匣開啟"
                } else {
                    "關閉設定後，仍可從系統匣開啟"
                }
            } else {
                &self.status
            };
            let mut r = rect(d, [24, foot + 48, 288, 50]);
            let old = SelectObject(dc, self.small);
            SetBkMode(dc, TRANSPARENT as i32);
            SetTextColor(
                dc,
                if self.status.is_empty() {
                    MUTED
                } else {
                    ACCENT
                },
            );
            r.top += px(if message.chars().count() > 20 { 4 } else { 13 }, d);
            DrawTextW(
                dc,
                wide(message).as_ptr(),
                -1,
                &mut r,
                DT_WORDBREAK | DT_END_ELLIPSIS | DT_NOPREFIX,
            );
            SelectObject(dc, old);
            return;
        }
        let pos = |x, y, w, h| rect(d, [x, y - self.scroll, w, h]);
        let l = |x, y, w, h, t: &str| label(dc, self.normal, INK, pos(x, y, w, h), t, 0);
        let hint = |x, y, w, h, t: &str| label(dc, self.small, MUTED, pos(x, y, w, h), t, 0);
        let (path, managed) = if self.cursor {
            (&s.cursor_gif_path, &s.cursor_managed_asset)
        } else {
            (&s.gif_path, &s.desktop_managed_asset)
        };
        let source = if path.trim().is_empty() {
            managed
        } else {
            path
        };
        let display = Path::new(source)
            .file_name()
            .and_then(|p| p.to_str())
            .filter(|p| !p.is_empty())
            .unwrap_or("內建預設角色");
        let tile = pos(24, 12, 160, 128);
        if RectVisible(dc, &tile) != 0 {
            fill(dc, &tile, rgb(0xf6f9fa));
            for y in 0..16 {
                for x in 0..20 {
                    if (x + y) % 2 == 0 {
                        fill(dc, &pos(24 + x * 8, 12 + y * 8, 8, 8), rgb(0xe8eff0));
                    }
                }
            }
            if let Some(image) = &self.pictures[self.cursor as usize] {
                let ratio =
                    (px(148, d) as f64 / image.w as f64).min(px(116, d) as f64 / image.h as f64);
                let w = ((image.w as f64 * ratio).round() as i32).max(1);
                let h = ((image.h as f64 * ratio).round() as i32).max(1);
                let blend = BLENDFUNCTION {
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                    ..Default::default()
                };
                GdiAlphaBlend(
                    dc,
                    (tile.left + tile.right - w) / 2,
                    (tile.top + tile.bottom - h) / 2,
                    w,
                    h,
                    image.dc,
                    0,
                    0,
                    image.w,
                    image.h,
                    blend,
                );
            } else {
                label(dc, self.small, MUTED, tile, "正在載入動畫…", DT_CENTER);
            }
        }
        label(dc, self.strong, INK, pos(204, 10, 412, 28), display, 0);
        l(204, 84, 96, 26, "原圖朝向");
        hint(
            204,
            114,
            416,
            24,
            if self.cursor {
                "拖入單一 GIF 會立即套用到游標精靈"
            } else {
                "拖入單一 GIF 會立即套用到桌面寵物"
            },
        );
        fill(dc, &pos(24, 154, 588, 1), LIGHT);
        for (i, n) in NUMBERS.iter().enumerate() {
            if self.cursor != (i >= 3) || (i == 2 && s.mode == WalkMode::CustomSegment) {
                continue;
            }
            l(24, n.y, 124, 30, n.label);
            hint(576, n.y, 44, 30, n.unit);
        }
        if self.cursor {
            hint(24, 156, 588, 24, CURSOR_PREVIEW_HINT);
            fill(dc, &pos(24, 308, 588, 1), LIGHT);
            l(24, 324, 124, 28, "跟隨方式");
            l(24, 404, 124, 28, "朝向模式");
            l(24, 452, 124, 28, "顯示選項");
            hint(156, 478, 460, 24, "游標精靈固定置頂，不會攔截滑鼠操作");
        } else {
            hint(24, 156, 588, 24, DESKTOP_PREVIEW_HINT);
            fill(dc, &pos(24, 268, 588, 1), LIGHT);
            l(24, 280, 124, 26, "目標螢幕");
            l(24, 316, 124, 28, "行走方式");
            if s.mode == WalkMode::Taskbar {
                hint(412, 396, 204, 28, "正值向下，負值向上");
            } else {
                l(24, 360, 124, 28, "水平區間");
                hint(
                    156,
                    398,
                    456,
                    28,
                    &format!(
                        "左緣 {}    右緣 {}    基準 Y {} px",
                        s.custom_left_px, s.custom_right_px, s.custom_baseline_y_px
                    ),
                );
            }
            fill(dc, &pos(24, 438, 588, 1), LIGHT);
            l(24, 452, 124, 28, "視窗選項");
            hint(448, 452, 173, 28, "全螢幕時自動隱藏");
        }
    }
}

struct Dib {
    dc: HDC,
    bmp: HBITMAP,
    original: HGDIOBJ,
    bits: *mut u8,
    w: i32,
    h: i32,
}
impl Dib {
    unsafe fn new(w: i32, h: i32) -> Result<Self, String> {
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return Err("CreateCompatibleDC".into());
        }
        let mut bits = null_mut();
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let bmp = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return Err("CreateDIBSection".into());
        }
        let original = SelectObject(dc, bmp);
        Ok(Self {
            dc,
            bmp,
            original,
            bits: bits.cast(),
            w,
            h,
        })
    }
    unsafe fn write_png(&self, path: &Path) -> Result<(), String> {
        let mut token = 0;
        let init = GdiplusStartupInput {
            GdiplusVersion: 1,
            SuppressExternalCodecs: 1,
            ..Default::default()
        };
        if GdiplusStartup(&mut token, &init, null_mut()) != 0 {
            return Err("GDI+ startup".into());
        }
        GdiFlush();
        let mut image = null_mut();
        // PixelFormat32bppRGB ignores GDI's undefined fourth byte.
        let mut result =
            GdipCreateBitmapFromScan0(self.w, self.h, self.w * 4, 0x22009, self.bits, &mut image);
        if result == 0 {
            let png = GUID::from_u128(0x557cf406_1a04_11d3_9a73_0000f81ef32e);
            let name: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            result = GdipSaveImageToFile(image.cast(), name.as_ptr(), &png, null());
            GdipDisposeImage(image.cast());
        }
        GdiplusShutdown(token);
        if result == 0 {
            Ok(())
        } else {
            Err(format!("PNG encoding failed ({result})"))
        }
    }
}
impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.original);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}
impl Ui {
    /// WM_PRINT is requested only for our own hidden controls. No desktop capture.
    pub(super) unsafe fn snapshot(&self, path: &Path) -> Result<(), String> {
        let size = client(self.hwnd);
        let target = Dib::new(size.right, size.bottom)?;
        let dc = target.dc;
        {
            let view = self.shared.view.borrow();
            view.content(dc, size, false);
            let state = SaveDC(dc);
            SetViewportOrgEx(dc, 0, px(HEAD, self.dpi), null_mut());
            view.content(dc, client(self.pane), true);
            RestoreDC(dc, state);
        }
        for c in &self.children {
            if !c.visible(self.cursor, self.draft.mode == WalkMode::CustomSegment) {
                continue;
            }
            let mut r = RECT::default();
            GetWindowRect(c.hwnd, &mut r);
            MapWindowPoints(null_mut(), self.hwnd, (&mut r as *mut RECT).cast(), 2);
            let state = SaveDC(dc);
            IntersectClipRect(dc, r.left, r.top, r.right, r.bottom);
            SetViewportOrgEx(dc, r.left, r.top, null_mut());
            SendMessageW(
                c.hwnd,
                WM_PRINT,
                dc as usize,
                (PRF_CLIENT | PRF_NONCLIENT | PRF_CHILDREN | PRF_ERASEBKGND) as isize,
            );
            RestoreDC(dc, state);
        }
        target.write_png(path)
    }
}
