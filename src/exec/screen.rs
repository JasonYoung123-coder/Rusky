//! 截主显示器（物理像素），缩到长边 1440 以内。坐标系与控件快照一致（都按每显示器 DPI 感知读取）。

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SelectObject,
    SetBrushOrgEx, SetStretchBltMode, StretchBlt, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HALFTONE, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY, SRCCOPY,
};
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};

use super::frame::{scaled, Frame};
use super::map::Bounds;

/// 在本线程临时切到每显示器 DPI 感知，结束时恢复
struct DpiScope(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT);

impl DpiScope {
    fn new() -> Self {
        Self(unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) })
    }
}

impl Drop for DpiScope {
    fn drop(&mut self) {
        if !self.0 .0.is_null() {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }
}

fn primary_rect() -> Option<RECT> {
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info).as_bool().then_some(info.rcMonitor)
    }
}

/// 主显示器在屏幕上的位置（物理像素）
pub fn display_bounds() -> Option<Bounds> {
    let _dpi = DpiScope::new();
    let r = primary_rect()?;
    let (width, height) = ((r.right - r.left) as f64, (r.bottom - r.top) as f64);
    (width > 0.0 && height > 0.0).then_some(Bounds { x: r.left as f64, y: r.top as f64, width, height })
}

/// 截主显示器一帧
pub fn capture() -> Option<Frame> {
    let _dpi = DpiScope::new();
    let r = primary_rect()?;
    let (sw, sh) = (r.right - r.left, r.bottom - r.top);
    if sw <= 0 || sh <= 0 {
        return None;
    }
    let (w, h) = scaled(sw as u32, sh as u32);
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let memory = CreateCompatibleDC(screen);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32), // 自上而下
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let result = match CreateDIBSection(memory, &info, DIB_RGB_COLORS, &mut bits, None, 0) {
            Ok(bitmap) if !bits.is_null() => {
                let old = SelectObject(memory, bitmap);
                SetStretchBltMode(memory, HALFTONE);
                let _ = SetBrushOrgEx(memory, 0, 0, None);
                let ok = StretchBlt(memory, 0, 0, w as i32, h as i32, screen, r.left, r.top, sw, sh, SRCCOPY).as_bool();
                let frame = ok.then(|| {
                    let len = (w * h * 4) as usize;
                    let mut bgra = std::slice::from_raw_parts(bits as *const u8, len).to_vec();
                    // GDI 不保证 alpha，统一填满，比对时只看颜色
                    bgra.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                    Frame { width: w, height: h, bgra }
                });
                SelectObject(memory, old);
                let _ = DeleteObject(bitmap);
                frame
            }
            _ => None,
        };
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        result
    }
}

/// 存成 BMP，便于人工核对截图（不含任何压缩）
pub fn save_bmp(frame: &Frame, path: &std::path::Path) -> std::io::Result<()> {
    let data = (frame.width * frame.height * 4) as u32;
    let mut out = Vec::with_capacity(54 + data as usize);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(54 + data).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(frame.width as i32).to_le_bytes());
    out.extend_from_slice(&(-(frame.height as i32)).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&32u16.to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&data.to_le_bytes());
    out.extend_from_slice(&[0; 16]);
    out.extend_from_slice(&frame.bgra);
    std::fs::write(path, out)
}
