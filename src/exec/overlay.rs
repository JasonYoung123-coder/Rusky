//! 原生浮层：一个盖住主显示器的透明窗口，用来标出位置（文字标签、框、线、编号）。
//!
//! - 点击穿透、不抢焦点、不进任务栏、始终在最上层
//! - 用 SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) 排除出截图：门控截屏比对、发给模型的画面里都没有它，
//!   画出来的标记不会被当成"画面变了"，也不会反过来被模型读到
//! - 窗口在自己的线程上跑消息循环；别的线程只放下要画的内容再发一条消息
//! - 标记 7 秒后自动消失，编号 20 秒
//! 外观参考 Opensky 的 app/overlay.js、app/label.css（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。

use std::ffi::c_void;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, CreateFontW, DeleteDC, DeleteObject, DrawTextW, GdiFlush, GetDC, ReleaseDC, SelectObject, SetBkMode,
    SetTextColor, AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, CLIP_DEFAULT_PRECIS,
    DEFAULT_CHARSET, DIB_RGB_COLORS, DT_CALCRECT, DT_CENTER, DT_EDITCONTROL, DT_NOPREFIX, DT_WORDBREAK, OUT_DEFAULT_PRECIS, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForSystem;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, PostMessageW, RegisterClassExW, SetTimer, SetWindowDisplayAffinity,
    SetWindowPos, ShowWindow, TranslateMessage, UpdateLayeredWindow, HWND_TOPMOST, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_HIDE,
    SW_SHOWNOACTIVATE, ULW_ALPHA, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use super::paint::{place_box, place_caption, place_label, Canvas, Mask, Rect, ACCENT, EDGE, INK, SHADOW};
use super::screen;

pub const MARK_LIFETIME: Duration = Duration::from_secs(7);
pub const NUMBER_LIFETIME: Duration = Duration::from_secs(20);

/// 一个标记。label/box/line 的坐标是主显示器画面上的 0–1000；编号是已经排好的像素位置
#[derive(Debug, Clone, PartialEq)]
pub enum Mark {
    Label { x: f64, y: f64, text: String },
    Box { x: f64, y: f64, w: f64, h: f64, text: Option<String> },
    Line { x: f64, y: f64, w: f64, h: f64, text: Option<String> },
    Numbers(Vec<(f32, f32)>),
}

struct Scene {
    marks: Vec<Mark>,
    lifetime: Duration,
}

static WINDOW: OnceLock<Option<isize>> = OnceLock::new();
static PENDING: Mutex<Option<Scene>> = Mutex::new(None);
const TIMER: usize = 1;

fn hwnd(v: isize) -> HWND {
    HWND(v as *mut c_void)
}

/// 第一次用时在自己的线程上建窗口
fn window() -> Option<HWND> {
    let v = WINDOW.get_or_init(|| {
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("overlay".into())
            .spawn(move || unsafe { run(tx) })
            .ok()?;
        rx.recv_timeout(Duration::from_secs(5)).ok().flatten()
    });
    v.map(hwnd)
}

/// 画出这些标记（替换掉上一次的）
pub fn show(marks: Vec<Mark>) {
    let lifetime = if marks.iter().any(|m| matches!(m, Mark::Numbers(_))) { NUMBER_LIFETIME } else { MARK_LIFETIME };
    post(Some(Scene { marks, lifetime }));
}

/// 收起所有标记
pub fn clear() {
    if WINDOW.get().is_some() {
        post(Some(Scene { marks: Vec::new(), lifetime: Duration::ZERO }));
    }
}

fn post(scene: Option<Scene>) {
    *PENDING.lock().unwrap() = scene;
    if let Some(h) = window() {
        unsafe {
            let _ = PostMessageW(h, WM_APP, WPARAM(0), LPARAM(0));
        }
    }
}

unsafe fn run(ready: mpsc::Sender<Option<isize>>) {
    let Ok(module) = GetModuleHandleW(None) else {
        let _ = ready.send(None);
        return;
    };
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(proc),
        hInstance: module.into(),
        lpszClassName: w!("RuskyOverlay"),
        ..Default::default()
    };
    RegisterClassExW(&class);
    let style = WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    let Ok(h) = CreateWindowExW(style, w!("RuskyOverlay"), w!("Rusky"), WS_POPUP, 0, 0, 1, 1, None, None, module, None) else {
        let _ = ready.send(None);
        return;
    };
    // 排除出截图；老系统不支持时宁可不画
    if SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE).is_err() {
        let _ = ready.send(None);
        return;
    }
    let _ = ready.send(Some(h.0 as isize));
    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe extern "system" fn proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP => {
            let scene = PENDING.lock().unwrap().take();
            if let Some(scene) = scene {
                let _ = KillTimer(h, TIMER);
                if scene.marks.is_empty() || !render(h, &scene.marks) {
                    let _ = ShowWindow(h, SW_HIDE);
                } else {
                    SetTimer(h, TIMER, scene.lifetime.as_millis() as u32, None);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            let _ = KillTimer(h, TIMER);
            let _ = ShowWindow(h, SW_HIDE);
            LRESULT(0)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    }
}

/// 界面缩放：100% 为 1
pub fn scale() -> f32 {
    (unsafe { GetDpiForSystem() } as f32 / 96.0).max(1.0)
}

/// 用系统字体排一段文字，返回覆盖率遮罩。最宽 max_width，超出自动换行
fn text_mask(text: &str, size: f32, max_width: f32, center: bool) -> Option<Mask> {
    let mut wide: Vec<u16> = text.chars().take(200).collect::<String>().encode_utf16().collect();
    if wide.is_empty() {
        return None;
    }
    unsafe {
        let dc = CreateCompatibleDC(None);
        let font = CreateFontW(
            -(size.round() as i32),
            0,
            0,
            0,
            600,
            0,
            0,
            0,
            DEFAULT_CHARSET.0 as u32,
            OUT_DEFAULT_PRECIS.0 as u32,
            CLIP_DEFAULT_PRECIS.0 as u32,
            ANTIALIASED_QUALITY.0 as u32,
            0,
            w!("Microsoft YaHei UI"),
        );
        let old_font = SelectObject(dc, font);
        let format = DT_WORDBREAK | DT_NOPREFIX | DT_EDITCONTROL | if center { DT_CENTER } else { Default::default() };
        let mut rc = RECT { left: 0, top: 0, right: max_width.round() as i32, bottom: 0 };
        DrawTextW(dc, &mut wide, &mut rc, format | DT_CALCRECT);
        let (w, h) = (rc.right.max(1), rc.bottom.max(1));
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let mask = match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) if !bits.is_null() => {
                let old = SelectObject(dc, bitmap);
                // 黑底白字，绿色通道就是覆盖率（灰度抗锯齿，不用 ClearType 彩边）
                SetTextColor(dc, COLORREF(0x00ff_ffff));
                SetBkMode(dc, TRANSPARENT);
                let mut rc = RECT { left: 0, top: 0, right: w, bottom: h };
                DrawTextW(dc, &mut wide, &mut rc, format);
                let _ = GdiFlush();
                let px = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                let coverage = px.chunks_exact(4).map(|p| p[1]).collect();
                SelectObject(dc, old);
                let _ = DeleteObject(bitmap);
                Some(Mask { width: w as u32, height: h as u32, coverage })
            }
            _ => None,
        };
        SelectObject(dc, old_font);
        let _ = DeleteObject(font);
        let _ = DeleteDC(dc);
        mask
    }
}

/// 一个圆角气泡里的文字，画在 r 处（r 已经含内边距）
fn bubble(c: &mut Canvas, r: Rect, m: &Mask, s: f32) {
    let radius = 9.0 * s;
    c.fill_round_rect(r.moved(0.0, 4.0 * s).grow(2.0 * s), radius, SHADOW);
    c.fill_round_rect(r.grow(2.0 * s), radius + 2.0 * s, EDGE);
    c.fill_round_rect(r, radius, ACCENT);
    let x = r.x0 + (r.w() - m.width as f32) / 2.0;
    let y = r.y0 + (r.h() - m.height as f32) / 2.0;
    c.mask(x.round() as i64, y.round() as i64, m, INK);
}

fn padded(m: &Mask, s: f32) -> (f32, f32) {
    (m.width as f32 + 26.0 * s, m.height as f32 + 14.0 * s)
}

/// 画好整张画布并交给窗口。失败返回 false
unsafe fn render(h: HWND, marks: &[Mark]) -> bool {
    let Some(b) = screen::display_bounds() else { return false };
    let c = paint_scene(marks, b);
    present(h, &c, b.x as i32, b.y as i32)
}

/// 按主显示器的物理像素画出这些标记
pub fn paint_scene(marks: &[Mark], b: super::map::Bounds) -> Canvas {
    let (sw, sh) = (b.width as f32, b.height as f32);
    let s = scale();
    let mut c = Canvas::new(b.width as u32, b.height as u32);
    let px = |x: f64, y: f64| ((x * b.width / 1000.0) as f32, (y * b.height / 1000.0) as f32);
    let caption = |c: &mut Canvas, mark: Rect, text: &Option<String>| {
        if let Some(m) = text.as_deref().and_then(|t| text_mask(t, 15.0 * s, 280.0 * s, true)) {
            let (w, hh) = padded(&m, s);
            bubble(c, place_caption(mark, w, hh, (sw, sh), 12.0 * s), &m, s);
        }
    };
    for mark in marks {
        match mark {
            Mark::Label { x, y, text } => {
                let (x, y) = px(*x, *y);
                let Some(m) = text_mask(text, 15.0 * s, 280.0 * s, true) else { continue };
                let (w, hh) = padded(&m, s);
                let (r, below) = place_label(x, y, w, hh, (sw, sh), 38.0 * s);
                // 指针：尖端在 (x, y)，底边朝着气泡
                let (half, len) = (14.0 * s, 26.0 * s);
                let base = if below { y + len } else { y - len };
                let tri = [(x, y), (x - half, base), (x + half, base)];
                c.polygon(&tri, 2.5 * s, EDGE);
                c.polygon(&tri, 0.0, ACCENT);
                bubble(&mut c, r, &m, s);
            }
            Mark::Box { x, y, w, h: bh, text } => {
                let (x0, y0) = px(*x, *y);
                let (x1, y1) = px(x + w, y + bh);
                let r = place_box(x0, y0, x1 - x0, y1 - y0, (sw, sh), 10.0 * s);
                c.stroke_round_rect(r, 8.0 * s, 7.0 * s, EDGE);
                c.stroke_round_rect(r, 8.0 * s, 3.0 * s, ACCENT);
                caption(&mut c, r, text);
            }
            Mark::Line { x, y, w, h: lh, text } => {
                let a = px(*x, *y);
                let e = px(x + w, y + lh);
                c.line(a, e, 8.0 * s, EDGE);
                c.line(a, e, 4.0 * s, ACCENT);
                caption(&mut c, Rect { x0: a.0.min(e.0), y0: a.1.min(e.1), x1: a.0.max(e.0), y1: a.1.max(e.1) }, text);
            }
            Mark::Numbers(points) => {
                for (i, &(x, y)) in points.iter().enumerate() {
                    let Some(m) = text_mask(&(i + 1).to_string(), 14.0 * s, 100.0 * s, true) else { continue };
                    let side = (27.0 * s).max(m.width as f32 + 10.0 * s);
                    let r = Rect::new(x - side / 2.0, y - 13.5 * s, side, 27.0 * s);
                    bubble(&mut c, r, &m, s);
                }
            }
        }
    }
    c
}

/// 把画布贴到分层窗口上并显示（不激活）
unsafe fn present(h: HWND, c: &Canvas, x: i32, y: i32) -> bool {
    let screen_dc = GetDC(None);
    let dc = CreateCompatibleDC(screen_dc);
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: c.width as i32,
            biHeight: -(c.height as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = std::ptr::null_mut();
    let ok = match CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
        Ok(bitmap) if !bits.is_null() => {
            std::ptr::copy_nonoverlapping(c.px.as_ptr(), bits as *mut u8, c.px.len());
            let old = SelectObject(dc, bitmap);
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
            let pos = POINT { x, y };
            let size = SIZE { cx: c.width as i32, cy: c.height as i32 };
            let src = POINT { x: 0, y: 0 };
            let ok = UpdateLayeredWindow(h, screen_dc, Some(&pos), Some(&size), dc, Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA).is_ok();
            SelectObject(dc, old);
            let _ = DeleteObject(bitmap);
            ok
        }
        _ => false,
    };
    let _ = DeleteDC(dc);
    ReleaseDC(None, screen_dc);
    if ok {
        let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    ok
}

/// 浮层窗口现在是否显示着（截图看不到它，只能这样确认）
pub fn visible() -> bool {
    WINDOW.get().copied().flatten().is_some_and(|h| unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd(h)).as_bool() })
}

/// 浮层是否可用（窗口建好了、系统支持排除出截图）
pub fn available() -> bool {
    window().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_masks_have_ink() {
        let m = text_mask("指出静音按钮", 16.0, 280.0, true).expect("系统字体");
        assert!(m.width > 40 && m.height > 10, "{}×{}", m.width, m.height);
        assert!(m.coverage.iter().any(|&v| v > 200));
        let wrapped = text_mask(&"很长的一段说明文字".repeat(6), 16.0, 120.0, true).unwrap();
        assert!(wrapped.width <= 120 && wrapped.height > m.height * 2, "{}×{}", wrapped.width, wrapped.height);
        assert!(text_mask("", 16.0, 280.0, true).is_none());
    }
}
