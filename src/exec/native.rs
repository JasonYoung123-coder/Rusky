//! Windows 原生输入：前台程序识别、SendInput 键鼠、按键状态。输入路径上没有 shell 或辅助进程。
//! 移植自 Opensky 的 app/native.js 与 app/controls/front.js（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。
//! 会改变桌面状态的函数目前只供安全门控调用，不直接暴露给外部接口。
#![allow(dead_code)]

use anyhow::{bail, Result};

use super::keys::{self, KeyEvent};
use super::safety::App;
use super::takeover::{Pause, Point, TypeDriver};

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, BOOL, HWND, LPARAM, POINT};
use windows::Win32::System::Threading::{OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS, MOUSEEVENTF_LEFTDOWN,
    MOUSEEVENTF_LEFTUP, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_WHEEL, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetCursorPos, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
    SetCursorPos, SetForegroundWindow, ShowWindow, SW_RESTORE,
};

/// 前台窗口所属进程的 pid
pub fn foreground_pid() -> Option<u32> {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (pid != 0).then_some(pid)
    }
}

/// 进程的可执行文件名，例如 chrome.exe
pub fn process_name(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(handle, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut size).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let path = String::from_utf16_lossy(&buf[..size as usize]);
        path.rsplit('\\').next().filter(|s| !s.is_empty()).map(str::to_string)
    }
}

/// 接收按键或点击的程序。用来区分搜索框、终端和聊天窗口。只在本机使用；不知道时返回 None（调用方会先问）。
pub fn front_app() -> Option<App> {
    let id = process_name(foreground_pid()?)?;
    let name = id.strip_suffix(".exe").or_else(|| id.strip_suffix(".EXE")).unwrap_or(&id).to_string();
    Some(App { id, name })
}

pub fn foreground() -> isize {
    unsafe { GetForegroundWindow().0 as isize }
}

/// 前台窗口在屏幕上的位置（物理像素）
pub fn foreground_rect() -> Option<super::map::Bounds> {
    let mut r = windows::Win32::Foundation::RECT::default();
    unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowRect(GetForegroundWindow(), &mut r).ok()? };
    Some(super::map::Bounds { x: r.left as f64, y: r.top as f64, width: (r.right - r.left) as f64, height: (r.bottom - r.top) as f64 })
}

pub fn held(vk: i32) -> i16 {
    unsafe { GetAsyncKeyState(vk) }
}

fn send(inputs: &[INPUT]) -> Result<()> {
    let n = unsafe { SendInput(inputs, std::mem::size_of::<INPUT>() as i32) };
    if n as usize != inputs.len() {
        bail!("Windows 拦截了输入（目标窗口权限更高，或被安全软件阻止）");
    }
    Ok(())
}

pub fn send_key(e: KeyEvent) -> Result<()> {
    send(&[INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: VIRTUAL_KEY(e.vk), wScan: e.scan, dwFlags: KEYBD_EVENT_FLAGS(e.flags), time: 0, dwExtraInfo: 0 },
        },
    }])
}

/// 按一个组合键，例如 "ctrl+shift+t"
pub fn press(chord: &str) -> Result<()> {
    keys::press_chord(chord, &mut send_key)
}

pub fn type_unicode(text: &str) -> Result<()> {
    for e in keys::unicode_events(text) {
        send_key(e)?;
    }
    Ok(())
}

fn mouse(flags: MOUSE_EVENT_FLAGS, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: data as u32, dwFlags: flags, time: 0, dwExtraInfo: 0 } },
    }
}

/// Windows 只让刚收到输入的程序把窗口带到前台。发一个不动的鼠标事件，再把这个资格让给要打开的程序
pub fn allow_front() {
    let _ = send(&[mouse(MOUSE_EVENT_FLAGS(0), 0)]);
    unsafe {
        let _ = AllowSetForegroundWindow(u32::MAX);
    }
}

/// 最上面一个符合条件的可见窗口（给的是标题和可执行文件名）；带到前台，最小化的先还原
pub fn bring_front(wanted: impl Fn(&str, &str) -> bool) -> bool {
    unsafe extern "system" fn collect(h: HWND, out: LPARAM) -> BOOL {
        (*(out.0 as *mut Vec<HWND>)).push(h);
        BOOL(1)
    }
    let mut all: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut _ as isize));
        for h in all {
            let mut title = [0u16; 256];
            let n = GetWindowTextW(h, &mut title) as usize;
            if n == 0 || !IsWindowVisible(h).as_bool() {
                continue;
            }
            let mut pid = 0;
            GetWindowThreadProcessId(h, Some(&mut pid));
            if !wanted(&String::from_utf16_lossy(&title[..n]), &process_name(pid).unwrap_or_default()) {
                continue;
            }
            if IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
            allow_front();
            return SetForegroundWindow(h).as_bool();
        }
    }
    false
}

pub fn cursor() -> Option<Point> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p) }.ok()?;
    Some(Point { x: p.x as f64, y: p.y as f64 })
}

pub fn move_to(p: Point) -> Result<()> {
    unsafe { SetCursorPos(p.x.round() as i32, p.y.round() as i32) }.map_err(|_| anyhow::anyhow!("Windows 没能移动鼠标"))
}

/// 在光标当前位置点击。调用前必须先把光标对准目标（见 takeover::align_pointer）。
pub fn click(right: bool, count: u32) -> Result<()> {
    let (down, up) = if right { (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP) } else { (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP) };
    for _ in 0..count {
        send(&[mouse(down, 0), mouse(up, 0)])?;
    }
    Ok(())
}

/// 发一次真正的鼠标移动。按着键拖动时只挪光标（SetCursorPos）不够：画图这类程序收不到中间的点
fn glide(p: Point) -> Result<()> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_MOVE, MOUSEEVENTF_VIRTUALDESK};
    use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN};
    let (x, y, w, h) = unsafe { (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN), GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN)) };
    // 整个虚拟屏幕分成 65536 份，取像素中间，换算回来不会差一格
    let unit = |v: f64, origin: i32, size: i32| ((v.round() - origin as f64 + 0.5) * 65536.0 / size.max(1) as f64) as i32;
    let mut m = mouse(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK, 0);
    m.Anonymous.mi.dx = unit(p.x, x, w);
    m.Anonymous.mi.dy = unit(p.y, y, h);
    send(&[m])
}

/// 按下左键，离开作用域时一定松开：中途出错、被停止、人接管都不能让键一直按着
struct Pressed;

impl Pressed {
    fn down() -> Result<Self> {
        send(&[mouse(MOUSEEVENTF_LEFTDOWN, 0)])?;
        Ok(Pressed)
    }
}

impl Drop for Pressed {
    fn drop(&mut self) {
        let _ = send(&[mouse(MOUSEEVENTF_LEFTUP, 0)]);
    }
}

/// 从光标现在的位置（路线的第一个点）按住左键走完整条路线。每小步都检查：要停就停，
/// 光标不在刚放的位置就是人动了鼠标
pub fn drag(route: &[Point], check: &mut dyn FnMut() -> Result<(), Pause>) -> Result<(), Pause> {
    let failed = |e: anyhow::Error| Pause::Failed(e.to_string());
    let wait = |ms| std::thread::sleep(std::time::Duration::from_millis(ms));
    let _pressed = Pressed::down().map_err(failed)?;
    wait(30);
    let mut last = route[0];
    for p in &route[1..] {
        check()?;
        if cursor().is_none_or(|now| super::takeover::moved_during_action(None, last, now)) {
            return Err(Pause::PointerMoved);
        }
        glide(*p).map_err(failed)?;
        last = *p;
        wait(4);
    }
    wait(30);
    Ok(())
}

/// 这个位置上的窗口属于哪个程序
pub fn app_at(p: Point) -> Option<String> {
    use windows::Win32::UI::WindowsAndMessaging::WindowFromPoint;
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(WindowFromPoint(POINT { x: p.x.round() as i32, y: p.y.round() as i32 }), Some(&mut pid)) };
    process_name(pid)
}

/// 本机日期和时间，写成给模型看的一句话
pub fn clock() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    crate::model::clock(t.wYear, t.wMonth, t.wDay, t.wDayOfWeek, t.wHour, t.wMinute)
}

/// 打开固定名单里的程序或文件夹（目标和参数来自 commands::APPS，不接受任意路径）
pub fn open(target: &str, args: &str) -> Result<()> {
    use windows::core::{HSTRING, PCWSTR};
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let file = HSTRING::from(target);
    let params = HSTRING::from(args);
    let r = unsafe {
        ShellExecuteW(None, windows::core::w!("open"), &file, if args.is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) }, PCWSTR::null(), SW_SHOWNORMAL)
    };
    if r.0 as isize <= 32 {
        bail!("没能打开 {target}");
    }
    Ok(())
}

/// 滚轮：dy 为正向下
pub fn scroll(dy: i32) -> Result<()> {
    send(&[mouse(MOUSEEVENTF_WHEEL, -dy)])
}

/// 真实的逐字输入驱动
pub struct Typist;

impl TypeDriver for Typist {
    fn active(&self) -> isize {
        foreground()
    }
    fn type_text(&mut self, character: &str) -> Result<(), Pause> {
        type_unicode(character).map_err(|e| Pause::Failed(e.to_string()))
    }
}

pub fn hwnd(value: isize) -> HWND {
    HWND(value as *mut _)
}
