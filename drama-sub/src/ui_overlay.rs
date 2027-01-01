use anyhow::{Context, Result};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_POINT_2F, D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_WORD_WRAPPING_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetMonitorInfoW,
    HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW,
    GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GWL_EXSTYLE, HICON, HTBOTTOM,
    HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP, HTTOPLEFT,
    HTTOPRIGHT, ICONINFO, IDC_ARROW, KillTimer, LoadCursorW, MF_CHECKED, MF_GRAYED, MF_POPUP,
    MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, MessageBoxW, MB_ICONINFORMATION, MB_OK,
    PostMessageW, PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_SHOWNORMAL,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TrackPopupMenu, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WM_APP, WM_DESTROY,
    WM_GETMINMAXINFO, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCHITTEST, WM_NCMOUSEMOVE,
    WM_RBUTTONUP, WM_SIZE, WM_TIMER, WNDCLASSEXW, HWND_TOPMOST, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP, MINMAXINFO,
};
use windows::core::{PCWSTR, w};

use crate::audio_wasapi::{BrowserProcess, enumerate_browsers};
use crate::logging::{log_error, log_file_path, log_info, recent_logs};

pub const WM_APP_UPDATE: u32 = WM_APP + 1;
pub const WM_APP_TRAY: u32 = WM_APP + 2;

const TIMER_FADE: usize = 1;
const TIMER_SMOKE_EXIT: usize = 2;
const TRAY_ICON_ID: u32 = 1001;

// Menu command IDs
const CMD_EXIT: usize = 2001;
const CMD_PAUSE: usize = 2002;
const CMD_CLICK_THROUGH: usize = 2003;
const CMD_RESET_POS: usize = 2004;
const CMD_VIEW_LOG: usize = 2005;
const CMD_FONT_22: usize = 2010;
const CMD_FONT_28: usize = 2011;
const CMD_FONT_36: usize = 2012;
const CMD_FONT_44: usize = 2013;
const CMD_OPACITY_35: usize = 2020;
const CMD_OPACITY_55: usize = 2021;
const CMD_OPACITY_75: usize = 2022;
const CMD_OPACITY_90: usize = 2023;
const CMD_FADE_4: usize = 2030;
const CMD_FADE_6: usize = 2031;
const CMD_FADE_10: usize = 2032;
const CMD_FADE_NEVER: usize = 2033;
const CMD_BROWSER_BASE: usize = 3000;

const TOOLBAR_HEIGHT: f32 = 30.0;
const RESIZE_BORDER: i32 = 10;

#[derive(Debug, Clone)]
pub enum UiMessage {
    Status(String),
    Subtitle(String),
    Error(String),
    SelectedBrowser(Option<u32>),
}

#[derive(Debug, Clone)]
pub enum UiCommand {
    SelectBrowser(u32),
    PauseCapture,
    Exit,
}

#[derive(Clone, Copy)]
struct ToolbarButton {
    id: ToolbarBtnId,
    label: &'static str,
    width: f32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ToolbarBtnId {
    Browser,
    FontDown,
    FontUp,
    Opacity,
    ClickThrough,
    Close,
}

const TOOLBAR_BUTTONS: &[ToolbarButton] = &[
    ToolbarButton {
        id: ToolbarBtnId::Browser,
        label: "Browser",
        width: 62.0,
    },
    ToolbarButton {
        id: ToolbarBtnId::FontDown,
        label: "A-",
        width: 30.0,
    },
    ToolbarButton {
        id: ToolbarBtnId::FontUp,
        label: "A+",
        width: 30.0,
    },
    ToolbarButton {
        id: ToolbarBtnId::Opacity,
        label: "BG",
        width: 32.0,
    },
    ToolbarButton {
        id: ToolbarBtnId::ClickThrough,
        label: "Lock",
        width: 42.0,
    },
    ToolbarButton {
        id: ToolbarBtnId::Close,
        label: "X",
        width: 26.0,
    },
];

struct OverlayState {
    hwnd: HWND,
    _d2d_factory: ID2D1Factory,
    render_target: ID2D1DCRenderTarget,
    dwrite_factory: IDWriteFactory,
    tray_icon: HICON,
    mem_dc: HDC,
    dib: HBITMAP,
    old_obj: HGDIOBJ,
    dib_w: i32,
    dib_h: i32,

    rx: mpsc::Receiver<UiMessage>,
    cmd_tx: mpsc::Sender<UiCommand>,

    status: String,
    subtitle: String,
    subtitle_alpha: f32,
    subtitle_updated_at: Option<Instant>,
    fade_after: Option<Duration>,
    fade_timer_active: bool,

    font_size: f32,
    bg_opacity: f32,
    click_through: bool,
    hovering: bool,
    selected_pid: Option<u32>,
    last_error: Option<String>,
    smoke_verified: bool,
}

enum PostAction {
    None,
    ShowTrayMenu,
    ShowBrowserMenu(i32, i32),
    ApplyClickThrough(bool),
    ResetPosition,
    ViewLog,
    ExitApp,
}

struct MenuSnapshot {
    status: String,
    selected_pid: Option<u32>,
    font_size: f32,
    bg_opacity: f32,
    fade_after: Option<Duration>,
    click_through: bool,
}

thread_local! {
    static STATE: RefCell<Option<OverlayState>> = const { RefCell::new(None) };
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn create_dib(w: i32, h: i32) -> Result<(HDC, HBITMAP, HGDIOBJ)> {
    let w = w.max(1);
    let h = h.max(1);
    unsafe {
        let mem_dc = CreateCompatibleDC(None);
        if mem_dc.is_invalid() {
            anyhow::bail!("CreateCompatibleDC failed");
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let dib = CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .context("CreateDIBSection failed")?;
        let old_obj = SelectObject(mem_dc, dib);
        Ok((mem_dc, dib, old_obj))
    }
}

fn create_tray_icon() -> Result<HICON> {
    const SZ: i32 = 32;
    let mut pixels = vec![0u32; (SZ * SZ) as usize];
    for y in 0..SZ {
        for x in 0..SZ {
            let dx = x - 16;
            let dy = y - 16;
            let dist_sq = dx * dx + dy * dy;
            let color = if dist_sq <= 14 * 14 {
                // Dark indigo rounded badge with subtle cyan rim & white subtitle bars
                if dist_sq >= 12 * 12 {
                    0xFF38BDF8u32
                } else if (19..=21).contains(&y) && (7..=24).contains(&x) {
                    0xFFFFFFFFu32
                } else if (13..=15).contains(&y) && (10..=21).contains(&x) {
                    0xFFE2E8F0u32
                } else {
                    0xFF0F172Au32
                }
            } else {
                0x00000000u32
            };
            pixels[(y * SZ + x) as usize] = color;
        }
    }

    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: SZ,
                biHeight: -SZ,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let hdc = CreateCompatibleDC(None);
        let color_bmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)?;
        if !bits.is_null() {
            std::ptr::copy_nonoverlapping(
                pixels.as_ptr() as *const u8,
                bits as *mut u8,
                pixels.len() * 4,
            );
        }
        let mask_bits = vec![0u8; (SZ * SZ / 8) as usize];
        let mask_bmp = windows::Win32::Graphics::Gdi::CreateBitmap(
            SZ,
            SZ,
            1,
            1,
            Some(mask_bits.as_ptr() as *const _),
        );
        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info)?;
        let _ = DeleteObject(color_bmp);
        let _ = DeleteObject(mask_bmp);
        let _ = DeleteDC(hdc);
        Ok(icon)
    }
}

fn add_tray_icon(hwnd: HWND, icon: HICON, tip: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY,
        hIcon: icon,
        ..Default::default()
    };
    let wide = to_wide_null(tip);
    let copy_len = wide.len().min(data.szTip.len());
    data.szTip[..copy_len].copy_from_slice(&wide[..copy_len]);
    if copy_len == data.szTip.len() {
        data.szTip[data.szTip.len() - 1] = 0;
    }
    unsafe {
        let _ = Shell_NotifyIconW(NIM_ADD, &data);
    }
}

fn update_tray_tip(hwnd: HWND, tip: &str) {
    let mut data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_TIP,
        ..Default::default()
    };
    let wide = to_wide_null(tip);
    let copy_len = wide.len().min(data.szTip.len());
    data.szTip[..copy_len].copy_from_slice(&wide[..copy_len]);
    if copy_len == data.szTip.len() {
        data.szTip[data.szTip.len() - 1] = 0;
    }
    unsafe {
        let _ = Shell_NotifyIconW(NIM_MODIFY, &data);
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let data = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &data);
    }
}

fn toolbar_button_rects(win_w: f32) -> Vec<(ToolbarBtnId, &'static str, D2D_RECT_F)> {
    let mut out = Vec::with_capacity(TOOLBAR_BUTTONS.len());
    let mut x = win_w - 8.0;
    for btn in TOOLBAR_BUTTONS.iter().rev() {
        x -= btn.width;
        out.push((
            btn.id,
            btn.label,
            D2D_RECT_F {
                left: x,
                top: 4.0,
                right: x + btn.width,
                bottom: TOOLBAR_HEIGHT - 2.0,
            },
        ));
        x -= 4.0;
    }
    out.reverse();
    out
}

fn make_text_format(
    factory: &IDWriteFactory,
    font_name: PCWSTR,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
) -> Result<IDWriteTextFormat> {
    unsafe {
        let fmt = factory.CreateTextFormat(
            font_name,
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            w!("zh-TW"),
        )?;
        fmt.SetTextAlignment(align)?;
        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER)?;
        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)?;
        Ok(fmt)
    }
}

fn work_area_for_cursor() -> RECT {
    unsafe {
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                return mi.rcWork;
            }
        }
        RECT {
            left: 0,
            top: 0,
            right: GetSystemMetrics(SM_CXSCREEN),
            bottom: GetSystemMetrics(SM_CYSCREEN),
        }
    }
}

fn default_window_rect(work: RECT) -> (i32, i32, i32, i32) {
    let mon_w = (work.right - work.left).max(640);
    let mon_h = (work.bottom - work.top).max(240);
    let w = (mon_w * 65 / 100).clamp(640, 1100).min(mon_w);
    let h = 156.min(mon_h);
    let x = work.left + (mon_w - w) / 2;
    let y = (work.bottom - h - 48).max(work.top);
    (x, y, w, h)
}

impl OverlayState {
    fn render_logged(&mut self) {
        if let Err(err) = self.render() {
            log_error(format!("Overlay render failed: {err:#}"));
        }
    }

    fn ensure_dib(&mut self, w: i32, h: i32) -> Result<()> {
        if self.dib_w == w && self.dib_h == h {
            return Ok(());
        }
        unsafe {
            SelectObject(self.mem_dc, self.old_obj);
            let _ = DeleteObject(self.dib);
            let _ = DeleteDC(self.mem_dc);
        }
        let (mem_dc, dib, old_obj) = create_dib(w, h)?;
        self.mem_dc = mem_dc;
        self.dib = dib;
        self.old_obj = old_obj;
        self.dib_w = w;
        self.dib_h = h;
        Ok(())
    }

    fn ensure_fade_timer(&mut self) {
        if self.fade_after.is_some() && !self.fade_timer_active {
            unsafe {
                SetTimer(self.hwnd, TIMER_FADE, 33, None);
            }
            self.fade_timer_active = true;
        } else if self.fade_after.is_none() && self.fade_timer_active {
            unsafe {
                let _ = KillTimer(self.hwnd, TIMER_FADE);
            }
            self.fade_timer_active = false;
        }
    }

    fn render(&mut self) -> Result<()> {
        let mut rect = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut rect)?;
        }
        let win_w = (rect.right - rect.left).max(200);
        let win_h = (rect.bottom - rect.top).max(80);
        self.ensure_dib(win_w, win_h)?;

        let bind_rect = RECT {
            left: 0,
            top: 0,
            right: win_w,
            bottom: win_h,
        };

        let has_visible_subtitle = !self.subtitle.is_empty() && self.subtitle_alpha > 0.01;
        let show_idle_status = self.subtitle.is_empty();
        let show_resting_box = !has_visible_subtitle && !show_idle_status && !self.click_through;
        let show_bg = self.hovering || show_idle_status || has_visible_subtitle || show_resting_box;
        let bg_alpha = if self.hovering {
            self.bg_opacity.max(0.55)
        } else if show_idle_status {
            self.bg_opacity.max(0.55)
        } else if has_visible_subtitle {
            self.bg_opacity * self.subtitle_alpha
        } else if show_resting_box {
            0.28
        } else {
            0.0
        };

        unsafe {
            self.render_target.BindDC(self.mem_dc, &bind_rect)?;
            self.render_target
                .SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.render_target.BeginDraw();
            self.render_target.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            let w_f = win_w as f32;
            let h_f = win_h as f32;

            if show_bg {
                let bg_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.04,
                        g: 0.06,
                        b: 0.10,
                        a: bg_alpha,
                    },
                    None,
                )?;
                let rounded = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 1.0,
                        top: 1.0,
                        right: w_f - 1.0,
                        bottom: h_f - 1.0,
                    },
                    radiusX: 12.0,
                    radiusY: 12.0,
                };
                self.render_target.FillRoundedRectangle(&rounded, &bg_brush);

                if self.hovering {
                    let border_brush = self.render_target.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.35,
                            g: 0.72,
                            b: 0.98,
                            a: 0.55,
                        },
                        None,
                    )?;
                    self.render_target
                        .DrawRoundedRectangle(&rounded, &border_brush, 1.5, None);
                } else if show_idle_status {
                    let border_brush = self.render_target.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 0.16,
                        },
                        None,
                    )?;
                    self.render_target
                        .DrawRoundedRectangle(&rounded, &border_brush, 1.0, None);
                } else if show_resting_box {
                    let border_brush = self.render_target.CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 0.14,
                        },
                        None,
                    )?;
                    self.render_target
                        .DrawRoundedRectangle(&rounded, &border_brush, 1.0, None);
                }
            }

            // Hover toolbar
            if self.hovering && !self.click_through {
                let bar_bg = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.10,
                        g: 0.14,
                        b: 0.22,
                        a: 0.78,
                    },
                    None,
                )?;
                let bar_rect = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: 4.0,
                        top: 3.0,
                        right: w_f - 4.0,
                        bottom: TOOLBAR_HEIGHT,
                    },
                    radiusX: 8.0,
                    radiusY: 8.0,
                };
                self.render_target.FillRoundedRectangle(&bar_rect, &bar_bg);

                let status_fmt = make_text_format(
                    &self.dwrite_factory,
                    w!("Microsoft JhengHei UI"),
                    12.0,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_LEADING,
                )?;
                let status_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.76,
                        g: 0.88,
                        b: 0.98,
                        a: 0.95,
                    },
                    None,
                )?;
                let status_w = to_wide_null(&self.status);
                let status_len = status_w.len().saturating_sub(1);
                let btn_rects = toolbar_button_rects(w_f);
                let status_right = btn_rects.first().map(|b| b.2.left - 8.0).unwrap_or(w_f - 12.0);
                if status_right > 16.0 {
                    self.render_target.DrawText(
                        &status_w[..status_len],
                        &status_fmt,
                        &D2D_RECT_F {
                            left: 14.0,
                            top: 3.0,
                            right: status_right,
                            bottom: TOOLBAR_HEIGHT,
                        },
                        &status_brush,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                let btn_fmt = make_text_format(
                    &self.dwrite_factory,
                    w!("Microsoft JhengHei UI"),
                    11.5,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                )?;
                let btn_bg = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.20,
                        g: 0.28,
                        b: 0.40,
                        a: 0.85,
                    },
                    None,
                )?;
                let btn_fg = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.95,
                        g: 0.97,
                        b: 1.0,
                        a: 0.95,
                    },
                    None,
                )?;

                for (_, label, r) in &btn_rects {
                    let rr = D2D1_ROUNDED_RECT {
                        rect: *r,
                        radiusX: 5.0,
                        radiusY: 5.0,
                    };
                    self.render_target.FillRoundedRectangle(&rr, &btn_bg);
                    let lbl_w = to_wide_null(label);
                    let lbl_len = lbl_w.len().saturating_sub(1);
                    self.render_target.DrawText(
                        &lbl_w[..lbl_len],
                        &btn_fmt,
                        r,
                        &btn_fg,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                    );
                }

                // Bottom-right resize grip indicator
                let grip_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.72,
                        g: 0.82,
                        b: 0.94,
                        a: 0.65,
                    },
                    None,
                )?;
                for i in 0..3 {
                    let off = (i as f32) * 5.0 + 5.0;
                    self.render_target.DrawLine(
                        D2D_POINT_2F {
                            x: w_f - off,
                            y: h_f - 4.0,
                        },
                        D2D_POINT_2F {
                            x: w_f - 4.0,
                            y: h_f - off,
                        },
                        &grip_brush,
                        1.4,
                        None,
                    );
                }
            }

            // Traditional Chinese subtitle text only (or centered status while loading/ready/paused/error)
            if show_idle_status {
                let top_pad = if self.hovering && !self.click_through {
                    TOOLBAR_HEIGHT + 4.0
                } else {
                    10.0
                };
                let text_rect = D2D_RECT_F {
                    left: 18.0,
                    top: top_pad,
                    right: (w_f - 18.0).max(20.0),
                    bottom: (h_f - 10.0).max(top_pad + 10.0),
                };
                let status_fmt = make_text_format(
                    &self.dwrite_factory,
                    w!("Microsoft JhengHei UI"),
                    16.0,
                    DWRITE_FONT_WEIGHT_SEMI_BOLD,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                )?;
                let status_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.80,
                        g: 0.86,
                        b: 0.94,
                        a: 0.92,
                    },
                    None,
                )?;
                let st_w = to_wide_null(&self.status);
                let st_len = st_w.len().saturating_sub(1);
                self.render_target.DrawText(
                    &st_w[..st_len],
                    &status_fmt,
                    &text_rect,
                    &status_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                );
            } else if !self.subtitle.is_empty() && self.subtitle_alpha > 0.01 {
                let top_pad = if self.hovering && !self.click_through {
                    TOOLBAR_HEIGHT + 4.0
                } else {
                    10.0
                };
                let text_rect = D2D_RECT_F {
                    left: 18.0,
                    top: top_pad,
                    right: (w_f - 18.0).max(20.0),
                    bottom: (h_f - 10.0).max(top_pad + 10.0),
                };
                let shadow_rect = D2D_RECT_F {
                    left: text_rect.left + 1.5,
                    top: text_rect.top + 1.5,
                    right: text_rect.right + 1.5,
                    bottom: text_rect.bottom + 1.5,
                };

                let fmt = make_text_format(
                    &self.dwrite_factory,
                    w!("Microsoft JhengHei UI"),
                    self.font_size,
                    DWRITE_FONT_WEIGHT_BOLD,
                    DWRITE_TEXT_ALIGNMENT_CENTER,
                )?;
                let shadow_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.90 * self.subtitle_alpha,
                    },
                    None,
                )?;
                let text_brush = self.render_target.CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.99,
                        g: 0.99,
                        b: 0.96,
                        a: self.subtitle_alpha,
                    },
                    None,
                )?;

                let sub_w = to_wide_null(&self.subtitle);
                let sub_len = sub_w.len().saturating_sub(1);
                self.render_target.DrawText(
                    &sub_w[..sub_len],
                    &fmt,
                    &shadow_rect,
                    &shadow_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                );
                self.render_target.DrawText(
                    &sub_w[..sub_len],
                    &fmt,
                    &text_rect,
                    &text_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    windows::Win32::Graphics::DirectWrite::DWRITE_MEASURING_MODE_NATURAL,
                );
            }

            self.render_target
                .EndDraw(None, None)
                .context("Direct2D EndDraw failed")?;

            let dst_pt = POINT {
                x: rect.left,
                y: rect.top,
            };
            let size = SIZE {
                cx: win_w,
                cy: win_h,
            };
            let src_pt = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                None,
                Some(&dst_pt),
                Some(&size),
                self.mem_dc,
                Some(&src_pt),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )
            .context("UpdateLayeredWindow failed")?;
        }

        self.smoke_verified = true;
        Ok(())
    }

    fn drain_messages(&mut self) {
        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                UiMessage::Status(s) => {
                    self.status = s.clone();
                    update_tray_tip(self.hwnd, &format!("drama-sub — {s}"));
                }
                UiMessage::Subtitle(text) => {
                    self.subtitle = text;
                    self.subtitle_alpha = 1.0;
                    self.subtitle_updated_at = Some(Instant::now());
                    self.ensure_fade_timer();
                }
                UiMessage::Error(err) => {
                    self.last_error = Some(err.clone());
                    self.status = format!("Error: {err}");
                    update_tray_tip(self.hwnd, "drama-sub — Error (see tray > View Log)");
                }
                UiMessage::SelectedBrowser(pid) => {
                    self.selected_pid = pid;
                }
            }
        }
        self.render_logged();
    }
}

fn take_menu_snapshot() -> Option<MenuSnapshot> {
    STATE.with(|cell| {
        let borrow = cell.try_borrow().ok()?;
        let s = borrow.as_ref()?;
        Some(MenuSnapshot {
            status: s.status.clone(),
            selected_pid: s.selected_pid,
            font_size: s.font_size,
            bg_opacity: s.bg_opacity,
            fade_after: s.fade_after,
            click_through: s.click_through,
        })
    })
}

fn execute_post_action(hwnd: HWND, action: PostAction) {
    match action {
        PostAction::None => {}
        PostAction::ShowTrayMenu => show_tray_menu(hwnd),
        PostAction::ShowBrowserMenu(x, y) => show_browser_menu_at(hwnd, x, y),
        PostAction::ApplyClickThrough(enabled) => {
            STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut()
                    && let Some(state) = b.as_mut()
                {
                    state.click_through = enabled;
                    if enabled {
                        state.hovering = false;
                    }
                }
            });
            // Perform SetWindowPos with NO RefCell borrow held (may dispatch WM_NCHITTEST/WM_SIZE synchronously).
            unsafe {
                let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
                let new_ex = if enabled {
                    ex | (WS_EX_TRANSPARENT.0 as isize)
                } else {
                    ex & !(WS_EX_TRANSPARENT.0 as isize)
                };
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, new_ex);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                );
            }
            STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut()
                    && let Some(state) = b.as_mut()
                {
                    state.render_logged();
                }
            });
        }
        PostAction::ResetPosition => {
            let work = work_area_for_cursor();
            let (x, y, w, h) = default_window_rect(work);
            unsafe {
                let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
                let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
            }
            STATE.with(|cell| {
                if let Ok(mut b) = cell.try_borrow_mut()
                    && let Some(state) = b.as_mut()
                {
                    state.render_logged();
                }
            });
        }
        PostAction::ViewLog => {
            let path = log_file_path();
            if path.is_file() {
                let path_w = to_wide_null(&path.to_string_lossy());
                let notepad_w = to_wide_null("notepad.exe");
                unsafe {
                    ShellExecuteW(
                        hwnd,
                        w!("open"),
                        PCWSTR(notepad_w.as_ptr()),
                        PCWSTR(path_w.as_ptr()),
                        None,
                        SW_SHOWNORMAL,
                    );
                }
            } else {
                let text_w = to_wide_null(&recent_logs());
                let title_w = to_wide_null("drama-sub Log");
                unsafe {
                    MessageBoxW(
                        hwnd,
                        PCWSTR(text_w.as_ptr()),
                        PCWSTR(title_w.as_ptr()),
                        MB_OK | MB_ICONINFORMATION,
                    );
                }
            }
        }
        PostAction::ExitApp => {
            STATE.with(|cell| {
                if let Ok(b) = cell.try_borrow()
                    && let Some(state) = b.as_ref()
                {
                    let _ = state.cmd_tx.send(UiCommand::Exit);
                }
            });
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
        }
    }
}

fn show_browser_menu_at(hwnd: HWND, screen_x: i32, screen_y: i32) {
    let Some(snap) = take_menu_snapshot() else {
        return;
    };
    let browsers = enumerate_browsers();
    let cmd_id = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        if browsers.is_empty() {
            let empty_w = to_wide_null("No supported browsers running");
            let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(empty_w.as_ptr()));
        } else {
            for (i, b) in browsers.iter().enumerate() {
                let flags = if snap.selected_pid == Some(b.pid) {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let lbl = to_wide_null(&b.display_name);
                let _ = AppendMenuW(menu, flags, CMD_BROWSER_BASE + i, PCWSTR(lbl.as_ptr()));
            }
        }
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let pause_lbl = to_wide_null("Pause Capture");
        let _ = AppendMenuW(menu, MF_STRING, CMD_PAUSE, PCWSTR(pause_lbl.as_ptr()));

        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | windows::Win32::UI::WindowsAndMessaging::TPM_RETURNCMD,
            screen_x,
            screen_y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        cmd.0
    };
    if cmd_id > 0 {
        let action = handle_menu_cmd(cmd_id as usize, &browsers);
        execute_post_action(hwnd, action);
    }
}

fn show_tray_menu(hwnd: HWND) {
    let Some(snap) = take_menu_snapshot() else {
        return;
    };
    let browsers = enumerate_browsers();
    let cmd_id = unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };
        let status_txt = format!("Status: {}", snap.status);
        let status_w = to_wide_null(&status_txt);
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(status_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);

        let show_here_w = to_wide_null("Show Box Here (Current Monitor)");
        let _ = AppendMenuW(menu, MF_STRING, CMD_RESET_POS, PCWSTR(show_here_w.as_ptr()));

        // Select Browser submenu
        if let Ok(browser_menu) = CreatePopupMenu() {
            if browsers.is_empty() {
                let empty_w = to_wide_null("No supported browsers running");
                let _ = AppendMenuW(browser_menu, MF_STRING | MF_GRAYED, 0, PCWSTR(empty_w.as_ptr()));
            } else {
                for (i, b) in browsers.iter().enumerate() {
                    let flags = if snap.selected_pid == Some(b.pid) {
                        MF_STRING | MF_CHECKED
                    } else {
                        MF_STRING
                    };
                    let lbl = to_wide_null(&b.display_name);
                    let _ = AppendMenuW(
                        browser_menu,
                        flags,
                        CMD_BROWSER_BASE + i,
                        PCWSTR(lbl.as_ptr()),
                    );
                }
            }
            let _ = AppendMenuW(browser_menu, MF_SEPARATOR, 0, None);
            let pause_w = to_wide_null("Pause Capture");
            let _ = AppendMenuW(browser_menu, MF_STRING, CMD_PAUSE, PCWSTR(pause_w.as_ptr()));

            let title_w = to_wide_null("Select Browser");
            let _ = AppendMenuW(
                menu,
                MF_POPUP,
                browser_menu.0 as usize,
                PCWSTR(title_w.as_ptr()),
            );
        }

        // Font Size submenu
        if let Ok(font_menu) = CreatePopupMenu() {
            for (id, sz) in [
                (CMD_FONT_22, 22.0f32),
                (CMD_FONT_28, 28.0f32),
                (CMD_FONT_36, 36.0f32),
                (CMD_FONT_44, 44.0f32),
            ] {
                let flags = if (snap.font_size - sz).abs() < 1.0 {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let lbl = to_wide_null(&format!("{sz:.0} pt"));
                let _ = AppendMenuW(font_menu, flags, id, PCWSTR(lbl.as_ptr()));
            }
            let title_w = to_wide_null("Font Size");
            let _ = AppendMenuW(menu, MF_POPUP, font_menu.0 as usize, PCWSTR(title_w.as_ptr()));
        }

        // Opacity submenu
        if let Ok(op_menu) = CreatePopupMenu() {
            for (id, val, label) in [
                (CMD_OPACITY_35, 0.35f32, "35%"),
                (CMD_OPACITY_55, 0.55f32, "55%"),
                (CMD_OPACITY_75, 0.75f32, "75%"),
                (CMD_OPACITY_90, 0.90f32, "90%"),
            ] {
                let flags = if (snap.bg_opacity - val).abs() < 0.05 {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let lbl = to_wide_null(label);
                let _ = AppendMenuW(op_menu, flags, id, PCWSTR(lbl.as_ptr()));
            }
            let title_w = to_wide_null("Opacity");
            let _ = AppendMenuW(menu, MF_POPUP, op_menu.0 as usize, PCWSTR(title_w.as_ptr()));
        }

        // Fade timeout submenu
        if let Ok(fade_menu) = CreatePopupMenu() {
            for (id, dur, label) in [
                (CMD_FADE_4, Some(Duration::from_secs(4)), "4 seconds"),
                (CMD_FADE_6, Some(Duration::from_secs(6)), "6 seconds"),
                (CMD_FADE_10, Some(Duration::from_secs(10)), "10 seconds"),
                (CMD_FADE_NEVER, None, "Never"),
            ] {
                let flags = if snap.fade_after == dur {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                let lbl = to_wide_null(label);
                let _ = AppendMenuW(fade_menu, flags, id, PCWSTR(lbl.as_ptr()));
            }
            let title_w = to_wide_null("Fade After Silence");
            let _ = AppendMenuW(menu, MF_POPUP, fade_menu.0 as usize, PCWSTR(title_w.as_ptr()));
        }

        let ct_flags = if snap.click_through {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING | MF_UNCHECKED
        };
        let ct_w = to_wide_null("Click-Through Mode");
        let _ = AppendMenuW(menu, ct_flags, CMD_CLICK_THROUGH, PCWSTR(ct_w.as_ptr()));

        let reset_w = to_wide_null("Reset / Move to Current Monitor");
        let _ = AppendMenuW(menu, MF_STRING, CMD_RESET_POS, PCWSTR(reset_w.as_ptr()));

        let log_w = to_wide_null("View Log");
        let _ = AppendMenuW(menu, MF_STRING, CMD_VIEW_LOG, PCWSTR(log_w.as_ptr()));

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let attr_w = to_wide_null("Built with PLaMo");
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(attr_w.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
        let exit_w = to_wide_null("Exit");
        let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, PCWSTR(exit_w.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | windows::Win32::UI::WindowsAndMessaging::TPM_RETURNCMD,
            pt.x,
            pt.y,
            0,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);
        cmd.0
    };
    if cmd_id > 0 {
        let action = handle_menu_cmd(cmd_id as usize, &browsers);
        execute_post_action(hwnd, action);
    }
}

fn handle_menu_cmd(cmd: usize, browsers: &[BrowserProcess]) -> PostAction {
    if cmd >= CMD_BROWSER_BASE {
        let idx = cmd - CMD_BROWSER_BASE;
        if let Some(b) = browsers.get(idx) {
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    state.selected_pid = Some(b.pid);
                    let _ = state.cmd_tx.send(UiCommand::SelectBrowser(b.pid));
                }
            });
        }
        return PostAction::None;
    }

    match cmd {
        CMD_CLICK_THROUGH => {
            let next = STATE
                .with(|cell| {
                    cell.try_borrow()
                        .ok()
                        .and_then(|b| b.as_ref().map(|s| !s.click_through))
                })
                .unwrap_or(false);
            PostAction::ApplyClickThrough(next)
        }
        CMD_RESET_POS => PostAction::ResetPosition,
        CMD_VIEW_LOG => PostAction::ViewLog,
        CMD_EXIT => PostAction::ExitApp,
        _ => {
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    match cmd {
                        CMD_PAUSE => {
                            state.selected_pid = None;
                            let _ = state.cmd_tx.send(UiCommand::PauseCapture);
                        }
                        CMD_FONT_22 => {
                            state.font_size = 22.0;
                            state.render_logged();
                        }
                        CMD_FONT_28 => {
                            state.font_size = 28.0;
                            state.render_logged();
                        }
                        CMD_FONT_36 => {
                            state.font_size = 36.0;
                            state.render_logged();
                        }
                        CMD_FONT_44 => {
                            state.font_size = 44.0;
                            state.render_logged();
                        }
                        CMD_OPACITY_35 => {
                            state.bg_opacity = 0.35;
                            state.render_logged();
                        }
                        CMD_OPACITY_55 => {
                            state.bg_opacity = 0.55;
                            state.render_logged();
                        }
                        CMD_OPACITY_75 => {
                            state.bg_opacity = 0.75;
                            state.render_logged();
                        }
                        CMD_OPACITY_90 => {
                            state.bg_opacity = 0.90;
                            state.render_logged();
                        }
                        CMD_FADE_4 => {
                            state.fade_after = Some(Duration::from_secs(4));
                            state.ensure_fade_timer();
                        }
                        CMD_FADE_6 => {
                            state.fade_after = Some(Duration::from_secs(6));
                            state.ensure_fade_timer();
                        }
                        CMD_FADE_10 => {
                            state.fade_after = Some(Duration::from_secs(10));
                            state.ensure_fade_timer();
                        }
                        CMD_FADE_NEVER => {
                            state.fade_after = None;
                            state.subtitle_alpha = 1.0;
                            state.ensure_fade_timer();
                            state.render_logged();
                        }
                        _ => {}
                    }
                }
            });
            PostAction::None
        }
    }
}

fn hit_test_toolbar_button(hwnd: HWND, screen_x: i32, screen_y: i32) -> Option<(ToolbarBtnId, POINT)> {
    let mut rect = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
    }
    let lx = (screen_x - rect.left) as f32;
    let ly = (screen_y - rect.top) as f32;
    let win_w = (rect.right - rect.left) as f32;
    for (id, _, r) in toolbar_button_rects(win_w) {
        if lx >= r.left && lx <= r.right && ly >= r.top && ly <= r.bottom {
            return Some((
                id,
                POINT {
                    x: screen_x,
                    y: screen_y,
                },
            ));
        }
    }
    None
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
        wnd_proc_inner(hwnd, msg, wparam, lparam)
    }));
    match res {
        Ok(lr) => lr,
        Err(_) => {
            log_error(format!("Recovered from panic inside wnd_proc (msg=0x{msg:X})"));
            LRESULT(0)
        }
    }
}

unsafe fn wnd_proc_inner(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_APP_UPDATE => {
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    state.drain_messages();
                }
            });
            LRESULT(0)
        }
        WM_APP_TRAY => {
            let ev = (lparam.0 & 0xFFFF) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP {
                execute_post_action(hwnd, PostAction::ShowTrayMenu);
            }
            LRESULT(0)
        }
        WM_NCHITTEST => {
            let click_through = STATE.with(|c| {
                c.try_borrow()
                    .ok()
                    .and_then(|b| b.as_ref().map(|s| s.click_through))
                    .unwrap_or(false)
            });
            if click_through {
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            let x = (lparam.0 & 0xFFFF) as i16 as i32;
            let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
            let mut rect = RECT::default();
            unsafe {
                let _ = GetWindowRect(hwnd, &mut rect);
            }

            let left = x - rect.left < RESIZE_BORDER;
            let right = rect.right - x < RESIZE_BORDER;
            let top = y - rect.top < RESIZE_BORDER;
            let bottom = rect.bottom - y < RESIZE_BORDER;
            if top && left {
                return LRESULT(HTTOPLEFT as isize);
            }
            if top && right {
                return LRESULT(HTTOPRIGHT as isize);
            }
            if bottom && left {
                return LRESULT(HTBOTTOMLEFT as isize);
            }
            if bottom && right {
                return LRESULT(HTBOTTOMRIGHT as isize);
            }
            if left {
                return LRESULT(HTLEFT as isize);
            }
            if right {
                return LRESULT(HTRIGHT as isize);
            }
            if top {
                return LRESULT(HTTOP as isize);
            }
            if bottom {
                return LRESULT(HTBOTTOM as isize);
            }

            if hit_test_toolbar_button(hwnd, x, y).is_some() {
                return LRESULT(HTCLIENT as isize);
            }
            // Drag anywhere else on the subtitle box
            LRESULT(HTCAPTION as isize)
        }
        WM_MOUSEMOVE | WM_NCMOUSEMOVE => {
            let is_nc = msg == WM_NCMOUSEMOVE;
            let mut should_render = false;
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                    && !state.click_through
                {
                    if !state.hovering {
                        state.hovering = true;
                        should_render = true;
                    }
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: if is_nc {
                            TME_LEAVE | TME_NONCLIENT
                        } else {
                            TME_LEAVE
                        },
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
            });
            if should_render {
                STATE.with(|c| {
                    if let Ok(mut borrow) = c.try_borrow_mut()
                        && let Some(s) = borrow.as_mut()
                    {
                        s.render_logged();
                    }
                });
            }
            if is_nc {
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            } else {
                LRESULT(0)
            }
        }
        x if x == windows::Win32::UI::Controls::WM_MOUSELEAVE || x == 0x02A2 /* WM_NCMOUSELEAVE */ =>
        {
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    let mut pt = POINT::default();
                    let mut rect = RECT::default();
                    unsafe {
                        let _ = GetCursorPos(&mut pt);
                        let _ = GetWindowRect(hwnd, &mut rect);
                    }
                    let inside = pt.x >= rect.left
                        && pt.x < rect.right
                        && pt.y >= rect.top
                        && pt.y < rect.bottom;
                    if !inside && state.hovering {
                        state.hovering = false;
                        state.render_logged();
                    }
                }
            });
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
            }
            if let Some((btn, screen_pt)) = hit_test_toolbar_button(hwnd, pt.x, pt.y) {
                let action = STATE
                    .with(|cell| {
                        let Ok(mut borrow) = cell.try_borrow_mut() else {
                            return PostAction::None;
                        };
                        let Some(state) = borrow.as_mut() else {
                            return PostAction::None;
                        };
                        match btn {
                            ToolbarBtnId::Browser => {
                                PostAction::ShowBrowserMenu(screen_pt.x, screen_pt.y)
                            }
                            ToolbarBtnId::FontDown => {
                                state.font_size = (state.font_size - 4.0).max(18.0);
                                state.render_logged();
                                PostAction::None
                            }
                            ToolbarBtnId::FontUp => {
                                state.font_size = (state.font_size + 4.0).min(56.0);
                                state.render_logged();
                                PostAction::None
                            }
                            ToolbarBtnId::Opacity => {
                                state.bg_opacity = match state.bg_opacity {
                                    x if x < 0.45 => 0.55,
                                    x if x < 0.65 => 0.75,
                                    x if x < 0.85 => 0.90,
                                    _ => 0.35,
                                };
                                state.render_logged();
                                PostAction::None
                            }
                            ToolbarBtnId::ClickThrough => {
                                PostAction::ApplyClickThrough(!state.click_through)
                            }
                            ToolbarBtnId::Close => PostAction::ExitApp,
                        }
                    });
                execute_post_action(hwnd, action);
            }
            LRESULT(0)
        }
        WM_GETMINMAXINFO => {
            if lparam.0 != 0 {
                unsafe {
                    let mmi = &mut *(lparam.0 as *mut MINMAXINFO);
                    mmi.ptMinTrackSize.x = 360;
                    mmi.ptMinTrackSize.y = 80;
                }
            }
            LRESULT(0)
        }
        WM_SIZE => {
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.as_mut()
                {
                    state.render_logged();
                }
            });
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_SMOKE_EXIT {
                log_info("Smoke UI timer fired; exiting cleanly.");
                unsafe {
                    let _ = KillTimer(hwnd, TIMER_SMOKE_EXIT);
                    let _ = DestroyWindow(hwnd);
                }
                return LRESULT(0);
            }
            if wparam.0 == TIMER_FADE {
                STATE.with(|cell| {
                    if let Ok(mut borrow) = cell.try_borrow_mut()
                        && let Some(state) = borrow.as_mut()
                    {
                        let Some(fade_after) = state.fade_after else {
                            unsafe {
                                let _ = KillTimer(hwnd, TIMER_FADE);
                            }
                            state.fade_timer_active = false;
                            return;
                        };
                        let Some(updated) = state.subtitle_updated_at else {
                            unsafe {
                                let _ = KillTimer(hwnd, TIMER_FADE);
                            }
                            state.fade_timer_active = false;
                            return;
                        };
                        let elapsed = updated.elapsed();
                        if elapsed >= fade_after {
                            let fade_progress =
                                ((elapsed - fade_after).as_secs_f32() / 0.8).clamp(0.0, 1.0);
                            state.subtitle_alpha = 1.0 - fade_progress;
                            state.render_logged();
                            if fade_progress >= 1.0 {
                                unsafe {
                                    let _ = KillTimer(hwnd, TIMER_FADE);
                                }
                                state.fade_timer_active = false;
                            }
                        }
                    }
                });
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            remove_tray_icon(hwnd);
            STATE.with(|cell| {
                if let Ok(mut borrow) = cell.try_borrow_mut()
                    && let Some(state) = borrow.take()
                {
                    unsafe {
                        let _ = DestroyIcon(state.tray_icon);
                        SelectObject(state.mem_dc, state.old_obj);
                        let _ = DeleteObject(state.dib);
                        let _ = DeleteDC(state.mem_dc);
                    }
                }
            });
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub struct UiHandle {
    pub hwnd: isize,
    tx: mpsc::Sender<UiMessage>,
}

impl Clone for UiHandle {
    fn clone(&self) -> Self {
        Self {
            hwnd: self.hwnd,
            tx: self.tx.clone(),
        }
    }
}

impl UiHandle {
    pub fn send(&self, msg: UiMessage) {
        let _ = self.tx.send(msg);
        unsafe {
            let _ = PostMessageW(HWND(self.hwnd as *mut _), WM_APP_UPDATE, WPARAM(0), LPARAM(0));
        }
    }

    pub fn status(&self, s: impl Into<String>) {
        self.send(UiMessage::Status(s.into()));
    }

    pub fn subtitle(&self, s: impl Into<String>) {
        self.send(UiMessage::Subtitle(s.into()));
    }

    pub fn error(&self, s: impl Into<String>) {
        self.send(UiMessage::Error(s.into()));
    }
}

pub fn run_overlay(
    initial_subtitle: Option<String>,
    smoke_ui_ms: Option<u64>,
    on_ready: impl FnOnce(UiHandle, mpsc::Receiver<UiCommand>),
) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let hinstance: HINSTANCE = GetModuleHandleW(None)?.into();
        let class_name = w!("DramaSubOverlayClass");

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinstance,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            lpszClassName: class_name,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let work = work_area_for_cursor();
        let (win_x, win_y, win_w, win_h) = default_window_rect(work);

        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            class_name,
            w!("drama-sub"),
            WS_POPUP,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            hinstance,
            None,
        )
        .context("CreateWindowExW failed for overlay window")?;

        let d2d_factory: ID2D1Factory =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
                .context("D2D1CreateFactory failed")?;
        let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            usage: D2D1_RENDER_TARGET_USAGE_NONE,
            minLevel: Default::default(),
        };
        let render_target = d2d_factory
            .CreateDCRenderTarget(&rt_props)
            .context("CreateDCRenderTarget failed")?;
        let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
            .context("DWriteCreateFactory failed")?;

        let (mem_dc, dib, old_obj) = create_dib(win_w, win_h)?;
        let tray_icon = create_tray_icon()?;
        add_tray_icon(hwnd, tray_icon, "drama-sub — Initializing...");

        let (msg_tx, msg_rx) = mpsc::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let has_init_sub = initial_subtitle.as_ref().is_some_and(|s| !s.is_empty());
        let mut state = OverlayState {
            hwnd,
            _d2d_factory: d2d_factory,
            render_target,
            dwrite_factory,
            tray_icon,
            mem_dc,
            dib,
            old_obj,
            dib_w: win_w,
            dib_h: win_h,
            rx: msg_rx,
            cmd_tx,
            status: "Initializing...".to_string(),
            subtitle: initial_subtitle.unwrap_or_default(),
            subtitle_alpha: if has_init_sub { 1.0 } else { 0.0 },
            subtitle_updated_at: if has_init_sub { Some(Instant::now()) } else { None },
            fade_after: Some(Duration::from_secs(6)),
            fade_timer_active: false,
            font_size: 28.0,
            bg_opacity: 0.72,
            click_through: false,
            hovering: false,
            selected_pid: None,
            last_error: None,
            smoke_verified: false,
        };
        state.render().context("Initial Direct2D render failed")?;
        if has_init_sub && smoke_ui_ms.is_none() {
            state.ensure_fade_timer();
        }
        STATE.with(|cell| {
            *cell.borrow_mut() = Some(state);
        });

        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);

        if let Some(ms) = smoke_ui_ms {
            SetTimer(hwnd, TIMER_SMOKE_EXIT, ms.max(100) as u32, None);
        }

        let handle = UiHandle {
            hwnd: hwnd.0 as isize,
            tx: msg_tx,
        };
        on_ready(handle, cmd_rx);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}
