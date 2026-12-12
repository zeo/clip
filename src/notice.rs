//! A small note in a corner of the game's screen that never takes focus and stays out of captures.

use std::cell::{Cell, RefCell};

use serde::{Deserialize, Serialize};
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HMODULE, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::{EnumResourceNamesW, GetModuleHandleW};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Default, Debug)]
#[serde(rename_all = "kebab-case")]
pub enum Corner {
    TopLeft,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

const SHOWN_MS: u32 = 2500;
const TEXT_LEFT: i32 = 76;
const TEXT_RIGHT: i32 = 20;
const TEXT: COLORREF = rgb(0xf2, 0xf2, 0xf2);
const GOOD: COLORREF = rgb(0x8f, 0xc4, 0x6a);
const BAD: COLORREF = rgb(0xff, 0x7a, 0x6e);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

thread_local! {
    static WINDOW: Cell<Option<HWND>> = const { Cell::new(None) };
    static SHOWING: RefCell<Option<Notice>> = const { RefCell::new(None) };
}

struct Notice {
    text: Vec<u16>,
    bad: bool,
    dpi: u32,
    icon: HICON,
}

impl Notice {
    fn new(text: Vec<u16>, bad: bool, dpi: u32) -> Self {
        // Use the nearest small frame from the exe's icon group, just for the lifetime
        // of this notice. Its resource id is chosen by the build tool.
        unsafe extern "system" fn camera(module: HMODULE, _: PCWSTR, name: PCWSTR, data: isize) -> BOOL {
            let note = &mut *(data as *mut Notice);
            let size = (22 * note.dpi as i32 / 96).min(64);
            if let Ok(handle) = LoadImageW(Some(module.into()), name, IMAGE_ICON, size, size, LR_DEFAULTCOLOR) {
                note.icon = HICON(handle.0);
            }
            false.into()
        }
        let mut note = Self { text, bad, dpi, icon: HICON::default() };
        if let Ok(module) = unsafe { GetModuleHandleW(None) } {
            let _ = unsafe { EnumResourceNamesW(Some(module), RT_GROUP_ICON, Some(camera), &raw mut note as isize) };
        }
        note
    }
}

impl Drop for Notice {
    fn drop(&mut self) {
        if !self.icon.is_invalid() {
            let _ = unsafe { DestroyIcon(self.icon) };
        }
    }
}

/// Shows `text` near `game` for a moment. Called from a thread that dispatches its window messages.
pub fn show(text: &str, bad: bool, corner: Corner, game: HWND) {
    let Some(window) = WINDOW.with(|w| w.get().or_else(|| create().inspect(|&made| w.set(Some(made))))) else {
        return;
    };
    unsafe {
        let monitor = MonitorFromWindow(game, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let (mut dpi, mut unused) = (96, 0);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut unused);
        let wide: Vec<u16> = text.encode_utf16().collect();
        let font = font(dpi);
        let dc = GetDC(Some(window));
        let old = SelectObject(dc, font.into());
        let mut measured = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &wide, &mut measured);
        SelectObject(dc, old);
        ReleaseDC(Some(window), dc);
        let _ = DeleteObject(font.into());
        SHOWING.set(Some(Notice::new(wide, bad, dpi)));

        let (x, y, width, height) = bounds(info.rcWork, corner, measured.cx, dpi);
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, width, height, SWP_NOACTIVATE | SWP_SHOWWINDOW);
        let _ = InvalidateRect(Some(window), None, true);
        SetTimer(Some(window), 1, SHOWN_MS, None);
    }
}

fn create() -> Option<HWND> {
    unsafe {
        let instance = GetModuleHandleW(None).ok()?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            lpszClassName: w!("clip-recorder-notice"),
            hCursor: LoadCursorW(None, IDC_ARROW).ok()?,
            ..Default::default()
        };
        RegisterClassW(&class);
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            w!("clip-recorder-notice"),
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .ok()?;
        // other recorders and screen shares leave it out, so it never ends up in someone's video
        let _ = SetWindowDisplayAffinity(window, WDA_EXCLUDEFROMCAPTURE);
        let round = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const round).cast(),
            size_of_val(&round) as u32,
        );
        Some(window)
    }
}

fn font(dpi: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -(13 * dpi as i32 / 96),
            0,
            0,
            0,
            FW_NORMAL.0 as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Lucida Sans Unicode"),
        )
    }
}

/// Room for the camera, the status light and the two ends of the inset. A long name
/// falls short of the opposite edge even on a narrow portrait monitor.
fn bounds(area: RECT, corner: Corner, text_width: i32, dpi: u32) -> (i32, i32, i32, i32) {
    let px = |n: i32| n * dpi as i32 / 96;
    let (margin, height) = (px(24), px(40));
    let width = (px(TEXT_LEFT) + text_width + px(TEXT_RIGHT)).min(area.right - area.left - 2 * margin).max(1);
    let x = match corner {
        Corner::TopLeft | Corner::BottomLeft => area.left + margin,
        Corner::TopRight | Corner::BottomRight => area.right - margin - width,
    };
    let y = match corner {
        Corner::TopLeft | Corner::TopRight => area.top + margin,
        Corner::BottomLeft | Corner::BottomRight => area.bottom - margin - height,
    };
    (x, y, width, height)
}

/// The window's graphite navigation bar, camera and inset status light (web/src/app.css).
/// Draw once in the recorder's popup: no webview or animation loop over the game.
fn draw(dc: HDC, area: RECT, note: &mut Notice) {
    let (dpi, bad) = (note.dpi, note.bad);
    let px = |n: i32| n * dpi as i32 / 96;
    let (width, height) = (area.right, area.bottom);
    let mid = height / 2;
    unsafe {
        let graphite = |x, y, level: u16| {
            let shade = level << 8;
            TRIVERTEX { x, y, Red: shade, Green: shade, Blue: shade, Alpha: 0 }
        };
        let band = |top, bottom, from, to| {
            let vertices = [graphite(0, top, from), graphite(width, bottom, to)];
            let rect = GRADIENT_RECT { UpperLeft: 0, LowerRight: 1 };
            let _ = GradientFill(dc, &vertices, (&raw const rect).cast(), 1, GRADIENT_FILL_RECT_V);
        };
        band(0, px(2), 0x82, 0x53);
        band(px(2), mid, 0x53, 0x3d);
        band(mid, height - px(3), 0x22, 0x1b);
        band(height - px(3), height, 0x1b, 0x05);

        let size = px(22);
        if !note.icon.is_invalid() {
            let _ = DrawIconEx(dc, px(10), mid - size / 2, note.icon, size, size, 0, None, DI_NORMAL);
        }

        let brush = SelectObject(dc, GetStockObject(DC_BRUSH));
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let seam = px(42);
        SetDCBrushColor(dc, rgb(0x12, 0x12, 0x12));
        let _ = Rectangle(dc, seam, 0, seam + 2, height + 1);
        SetDCBrushColor(dc, rgb(0x4a, 0x4a, 0x4a));
        let _ = Rectangle(dc, seam + 1, 0, seam + 3, height + 1);
        let inset = |offset, shade| {
            SetDCBrushColor(dc, rgb(shade, shade, shade));
            let _ = RoundRect(dc, px(50), px(7) + offset, width - px(7), height - px(7) + offset, px(22), px(22));
        };
        inset(1, 0x36);
        inset(-1, 0x0b);
        inset(0, 0x1c);

        let x = px(64);
        let radius = px(4);
        let lamp = |r: i32, color| {
            SetDCBrushColor(dc, color);
            let _ = Ellipse(dc, x - r, mid - r, x + r + 1, mid + r + 1);
        };
        lamp(radius + 1, rgb(0x05, 0x05, 0x05));
        lamp(radius, if bad { BAD } else { GOOD });
        SelectObject(dc, pen);
        SelectObject(dc, brush);

        let font = font(dpi);
        let old = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        let mut line = RECT { left: px(TEXT_LEFT), right: width - px(TEXT_RIGHT), ..area };
        let flags = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
        SetTextColor(dc, rgb(0, 0, 0));
        let mut shade = RECT { top: -1, bottom: height - 1, ..line };
        DrawTextW(dc, &mut note.text, &mut shade, flags);
        SetTextColor(dc, if bad { BAD } else { TEXT });
        DrawTextW(dc, &mut note.text, &mut line, flags);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
    }
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_TIMER => {
            let _ = KillTimer(Some(window), 1);
            let _ = ShowWindow(window, SW_HIDE);
            SHOWING.set(None);
            LRESULT(0)
        }
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(window, &mut paint);
            let mut area = RECT::default();
            let _ = GetClientRect(window, &mut area);
            SHOWING.with_borrow_mut(|s| {
                if let Some(note) = s {
                    draw(dc, area, note);
                }
            });
            let _ = EndPaint(window, &paint);
            LRESULT(0)
        }
        _ => DefWindowProcW(window, message, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitted_messages_keep_their_full_text_width_at_fractional_scaling() {
        let area = RECT { left: -1920, top: -90, right: 0, bottom: 990 };
        for dpi in [96, 120, 144, 168, 192, 288] {
            let px = |n: i32| n * dpi as i32 / 96;
            let (x, y, width, height) = bounds(area, Corner::default(), 251, dpi);
            assert_eq!(width - px(TEXT_LEFT) - px(TEXT_RIGHT), 251);
            assert_eq!(x + width, area.right - px(24));
            assert_eq!((y, height), (area.top + px(24), px(40)));
        }
    }

    #[test]
    fn long_messages_fit_the_work_area_from_every_corner() {
        let area = RECT { left: 200, top: 100, right: 920, bottom: 1380 };
        for corner in [Corner::TopLeft, Corner::TopRight, Corner::BottomLeft, Corner::BottomRight] {
            let (x, y, width, height) = bounds(area, corner, 3000, 192);
            assert_eq!((x, width, height), (248, 624, 80));
            assert_eq!(y, if matches!(corner, Corner::TopLeft | Corner::TopRight) { 148 } else { 1252 });
        }
    }
}
