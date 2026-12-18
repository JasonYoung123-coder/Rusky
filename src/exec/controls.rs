//! 前台窗口的可点控件：快照、核对、按下按钮。用原生 UI Automation，不启动 PowerShell。
//!
//! 规则与 Opensky 的 app/controls/windows.js 一致（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）：
//! - 只读按钮、链接、复选框、标签页、单选框、菜单项、开关；输入框、下拉框、数值框、密码框、屏幕外和禁用的一律不读；
//! - 名字只读当前值，不读文本和值模式；最多 96 个控件、512 个节点、32 层、600 毫秒；
//! - 控件和窗口的标识是 SHA-256 令牌，不暴露原生句柄；
//! - 控件中心点必须真的能命中它自己（没被遮挡）；
//! - "按下"只对按钮，用原生 Invoke，按之前重新核对窗口仍在前台、控件的令牌/名字/位置都没变。
//!
//! 一个应用的 provider 可能卡死，所以所有 UIA 调用都在独立的工作线程里做；超时就丢掉这个线程，下次换新的。

use std::sync::mpsc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::map::{Bounds, Control, Snapshot};

use windows::core::Interface;
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, POINT, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, SAFEARRAY};
use windows::Win32::System::Ole::{SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound};
use windows::Win32::System::Threading::{GetCurrentProcessId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WindowFromPoint, GA_ROOT};

const MAX_CONTROLS: usize = 96;
const MAX_NODES: i32 = 512;
const MAX_DEPTH: u32 = 32;
const WALK_BUDGET: Duration = Duration::from_millis(600);
/// 单次操作的总时限（与 Opensky 在 Windows 上的 2 秒一致）
pub const LIMIT: Duration = Duration::from_millis(2000);

#[allow(non_upper_case_globals)]
fn role_of(t: UIA_CONTROLTYPE_ID) -> Option<&'static str> {
    Some(match t {
        UIA_ButtonControlTypeId => "button",
        UIA_HyperlinkControlTypeId => "link",
        UIA_CheckBoxControlTypeId => "checkbox",
        UIA_TabItemControlTypeId => "tab",
        UIA_RadioButtonControlTypeId => "radio",
        UIA_MenuItemControlTypeId => "menuitem",
        _ => return None,
    })
}

fn sha(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

/// UIA 运行时 ID（SAFEARRAY of i32）拼成 "a.b.c"
unsafe fn runtime_id(e: &IUIAutomationElement) -> Result<String> {
    let psa: *mut SAFEARRAY = e.GetRuntimeId()?;
    if psa.is_null() {
        return Err(anyhow!("没有运行时 ID"));
    }
    let read = || -> Result<String> {
        let lo = SafeArrayGetLBound(psa, 1)?;
        let hi = SafeArrayGetUBound(psa, 1)?;
        let mut parts = Vec::new();
        for i in lo..=hi {
            let mut v = 0i32;
            SafeArrayGetElement(psa, &i, &mut v as *mut i32 as *mut _)?;
            parts.push(v.to_string());
        }
        Ok(parts.join("."))
    };
    let r = read();
    let _ = SafeArrayDestroy(psa);
    let id = r?;
    if id.is_empty() {
        return Err(anyhow!("没有运行时 ID"));
    }
    Ok(id)
}

fn identity(e: &IUIAutomationElement, prefix: &str) -> Result<String> {
    Ok(sha(&format!("{prefix}:{}", unsafe { runtime_id(e)? })))
}

fn process_start(pid: u32) -> u64 {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return 0 };
        let (mut c, mut e, mut k, mut u) = (FILETIME::default(), FILETIME::default(), FILETIME::default(), FILETIME::default());
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        if ok { ((c.dwHighDateTime as u64) << 32) | c.dwLowDateTime as u64 } else { 0 }
    }
}

/// 工作线程里的 UIA 客户端
struct Uia {
    uia: IUIAutomation,
    walker: IUIAutomationTreeWalker,
    cache: IUIAutomationCacheRequest,
}

impl Uia {
    unsafe fn new() -> Result<Self> {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok().context("初始化 COM 失败")?;
        // 每显示器 DPI 感知 v2：UIA 坐标和命中测试都用物理像素
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let uia: IUIAutomation = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).context("创建 UI Automation 失败")?;
        if let Ok(u2) = uia.cast::<IUIAutomation2>() {
            let _ = u2.SetConnectionTimeout(1500);
            let _ = u2.SetTransactionTimeout(1500);
        }
        let cache = uia.CreateCacheRequest()?;
        for p in [
            UIA_ControlTypePropertyId,
            UIA_ProcessIdPropertyId,
            UIA_IsPasswordPropertyId,
            UIA_IsOffscreenPropertyId,
            UIA_IsEnabledPropertyId,
            UIA_BoundingRectanglePropertyId,
        ] {
            cache.AddProperty(p)?;
        }
        let walker = uia.ControlViewWalker()?;
        Ok(Self { uia, walker, cache })
    }
}

/// 一次观察中的前台窗口
struct Active<'a> {
    u: &'a Uia,
    handle: HWND,
    owner: u32,
    me: u32,
    root: IUIAutomationElement,
    window: String,
}

impl<'a> Active<'a> {
    unsafe fn open(u: &'a Uia) -> Result<Self> {
        let me = GetCurrentProcessId();
        let handle = GetForegroundWindow();
        let mut owner = 0u32;
        GetWindowThreadProcessId(handle, Some(&mut owner));
        if handle.0.is_null() || owner == 0 || owner == me {
            return Err(anyhow!("没有可读的前台窗口"));
        }
        let root = u.uia.ElementFromHandle(handle)?;
        if root.CurrentProcessId()? as u32 == me || root.CurrentIsPassword()?.as_bool() || root.CurrentIsOffscreen()?.as_bool() {
            return Err(anyhow!("前台窗口不可读"));
        }
        let window = identity(&root, &format!("{owner}:{}:{}", process_start(owner), handle.0 as isize))?;
        let a = Self { u, handle, owner, me, root, window };
        if !a.is_active() {
            return Err(anyhow!("前台窗口不可用（最小化、隐藏或禁用）"));
        }
        Ok(a)
    }

    unsafe fn is_active(&self) -> bool {
        let mut pid = 0u32;
        !self.handle.0.is_null()
            && GetForegroundWindow() == self.handle
            && GetWindowThreadProcessId(self.handle, Some(&mut pid)) != 0
            && pid == self.owner
            && IsWindowVisible(self.handle).as_bool()
            && IsWindowEnabled(self.handle).as_bool()
            && !IsIconic(self.handle).as_bool()
    }

    unsafe fn bounds(&self) -> Option<Bounds> {
        let r = self.root.CurrentBoundingRectangle().ok()?;
        let b = Bounds { x: r.left as f64, y: r.top as f64, width: (r.right - r.left) as f64, height: (r.bottom - r.top) as f64 };
        (b.width > 0.0 && b.height > 0.0).then_some(b)
    }

    unsafe fn allowed(&self, e: &IUIAutomationElement) -> bool {
        let t = e.CachedControlType().unwrap_or_default();
        let pid = e.CachedProcessId().unwrap_or(0);
        pid > 0
            && pid as u32 != self.me
            && e.CachedIsEnabled().map(|b| b.as_bool()).unwrap_or(false)
            && !e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(true)
            && !e.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(true)
            && t != UIA_EditControlTypeId
            && t != UIA_ComboBoxControlTypeId
            && t != UIA_SpinnerControlTypeId
            && t != UIA_WindowControlTypeId
    }

    /// 屏幕上这一点真正命中的元素（按钮中心可能是它的文字或图标，往上找最多 4 层）
    unsafe fn hit(&self, x: i32, y: i32) -> Option<IUIAutomationElement> {
        let hwnd = WindowFromPoint(POINT { x, y });
        if hwnd.0.is_null() || GetAncestor(hwnd, GA_ROOT) != self.handle {
            return None;
        }
        let mut e = self.u.uia.ElementFromPoint(POINT { x, y }).ok()?;
        for _ in 0..4 {
            let t = e.CurrentControlType().ok()?;
            if t != UIA_TextControlTypeId && t != UIA_ImageControlTypeId {
                return Some(e);
            }
            e = self.u.walker.GetParentElement(&e).ok()?;
        }
        None
    }

    unsafe fn same(&self, a: &IUIAutomationElement, b: &IUIAutomationElement) -> bool {
        self.u.uia.CompareElements(a, b).map(|r| r.as_bool()).unwrap_or(false)
    }

    unsafe fn read(&self, e: &IUIAutomationElement) -> Option<Control> {
        let mut role = role_of(e.CachedControlType().ok()?)?;
        let RECT { left, top, right, bottom } = e.CachedBoundingRectangle().ok()?;
        let (w, h) = ((right - left) as f64, (bottom - top) as f64);
        if w < 1.0 || h < 1.0 {
            return None;
        }
        let cx = (left as f64 + w / 2.0).floor() as i32;
        let cy = (top as f64 + h / 2.0).floor() as i32;
        let hit = self.hit(cx, cy)?;
        if !self.same(e, &hit) {
            return None;
        }
        if role == "button" {
            let toggle = e.GetCurrentPropertyValue(UIA_IsTogglePatternAvailablePropertyId).ok().and_then(|v| bool::try_from(&v).ok());
            if toggle == Some(true) {
                role = "switch";
            }
        }
        // 名字只读当前值，不在整棵树上缓存，也不读文本/值模式
        let name = e.CurrentName().ok()?.to_string();
        if name.trim().is_empty() || name.encode_utf16().count() > 96 {
            return None;
        }
        let pid = e.CachedProcessId().ok()?;
        Some(Control {
            id: identity(e, &pid.to_string()).ok()?,
            role: role.into(),
            name,
            x: left as f64,
            y: top as f64,
            width: w,
            height: h,
        })
    }

    unsafe fn walk(&self) -> Vec<Control> {
        let mut out = Vec::new();
        let mut remaining = MAX_NODES;
        let started = Instant::now();
        self.visit(&self.root, 0, &mut out, &mut remaining, started);
        out
    }

    unsafe fn visit(&self, parent: &IUIAutomationElement, depth: u32, out: &mut Vec<Control>, remaining: &mut i32, started: Instant) {
        let done = |out: &Vec<Control>, remaining: i32| remaining <= 0 || started.elapsed() >= WALK_BUDGET || out.len() >= MAX_CONTROLS;
        if depth >= MAX_DEPTH || done(out, *remaining) {
            return;
        }
        let mut node = self.u.walker.GetFirstChildElementBuildCache(parent, &self.u.cache).ok();
        while let Some(n) = node {
            if done(out, *remaining) {
                return;
            }
            *remaining -= 1;
            if self.allowed(&n) {
                if let Some(row) = self.read(&n) {
                    out.push(row);
                }
                self.visit(&n, depth + 1, out, remaining, started);
            }
            if done(out, *remaining) {
                return;
            }
            node = self.u.walker.GetNextSiblingElementBuildCache(&n, &self.u.cache).ok();
        }
    }

    /// 这一点上的控件：自己和所有祖先都必须是允许读的，按钮还必须支持 Invoke
    unsafe fn probe(&self, x: i32, y: i32) -> Option<(IUIAutomationElement, Control)> {
        let hit = self.hit(x, y)?;
        let node = hit.BuildUpdatedCache(&self.u.cache).ok()?;
        let mut ancestor = Some(node.clone());
        for _ in 0..MAX_DEPTH {
            let a = ancestor?;
            if !self.allowed(&a) {
                return None;
            }
            let parent = self.u.walker.GetParentElementBuildCache(&a, &self.u.cache).ok();
            if parent.as_ref().is_some_and(|p| self.same(p, &self.root)) {
                let row = self.read(&node)?;
                if row.role == "button" && node.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).is_err() {
                    return None;
                }
                return Some((node, row));
            }
            ancestor = parent;
        }
        None
    }
}

fn center(c: &Control) -> (i32, i32) {
    ((c.x + c.width / 2.0).floor() as i32, (c.y + c.height / 2.0).floor() as i32)
}

/// 一次快照的结果
#[derive(Debug, Clone, Serialize)]
pub struct WindowView {
    pub snapshot: Snapshot,
    pub bounds: Bounds,
    pub ms: u64,
}

type Job = Box<dyn FnOnce(Option<&Uia>) + Send>;

/// 同一时间只做一个 UIA 操作。超时的线程会被丢弃（不再给它派活），下次启动新线程。
pub struct Access {
    tx: Mutex<Option<mpsc::Sender<Job>>>,
}

impl Default for Access {
    fn default() -> Self {
        Self::new()
    }
}

impl Access {
    pub const fn new() -> Self {
        Self { tx: Mutex::new(None) }
    }

    fn worker() -> mpsc::Sender<Job> {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new().name("rusky-uia".into()).spawn(move || {
            let uia = unsafe { Uia::new() }.ok();
            for job in rx {
                job(uia.as_ref());
            }
        });
        tx
    }

    fn run<T: Send + 'static>(&self, limit: Duration, f: impl FnOnce(&Uia) -> Option<T> + Send + 'static) -> Option<T> {
        let mut guard = self.tx.lock().ok()?;
        let tx = guard.get_or_insert_with(Self::worker).clone();
        let (rtx, rrx) = mpsc::channel();
        let job: Job = Box::new(move |u| {
            let _ = rtx.send(u.and_then(f));
        });
        if tx.send(job).is_err() {
            *guard = None;
            return None;
        }
        match rrx.recv_timeout(limit) {
            Ok(r) => r,
            Err(_) => {
                // 卡住或崩溃：丢掉这个线程
                *guard = None;
                None
            }
        }
    }

    /// 前台窗口的可点控件。读不到、超时、有重复令牌都返回 None。
    pub fn snapshot(&self) -> Option<WindowView> {
        self.run(LIMIT, |u| unsafe {
            let t = Instant::now();
            let a = Active::open(u).ok()?;
            let bounds = a.bounds()?;
            let controls = a.walk();
            if !a.is_active() {
                return None;
            }
            let mut ids: Vec<&str> = controls.iter().map(|c| c.id.as_str()).collect();
            ids.sort_unstable();
            ids.dedup();
            if ids.len() != controls.len() {
                return None;
            }
            Some(WindowView { snapshot: Snapshot { window: a.window.clone(), controls }, bounds, ms: t.elapsed().as_millis() as u64 })
        })
    }

    /// 目标是否还在：同一个窗口，中心点命中的仍是令牌、角色、名字、位置完全相同的控件
    pub fn matches(&self, window: &str, control: &Control) -> bool {
        let (window, control) = (window.to_string(), control.clone());
        self.run(LIMIT, move |u| unsafe {
            let a = Active::open(u).ok()?;
            if a.window != window {
                return Some(false);
            }
            let (x, y) = center(&control);
            let ok = a.probe(x, y).is_some_and(|(_, row)| row == control) && a.is_active();
            Some(ok)
        })
        .unwrap_or(false)
    }

    /// 用原生 Invoke 按下按钮。`check` 在核对完、按下前调用，返回 false（人接管了）就不按。
    /// 结果不确定（超时）时返回 false，调用方绝不能再补一次点击。
    pub fn press(&self, window: &str, control: &Control, check: impl Fn() -> bool + Send + 'static) -> bool {
        if control.role != "button" {
            return false;
        }
        let (window, control) = (window.to_string(), control.clone());
        self.run(LIMIT, move |u| unsafe {
            let a = Active::open(u).ok()?;
            if a.window != window {
                return Some(false);
            }
            let (x, y) = center(&control);
            let (target, row) = a.probe(x, y)?;
            if row != control || !check() {
                return Some(false);
            }
            let pattern = target.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId).ok()?;
            let current = target.BuildUpdatedCache(&a.u.cache).ok()?;
            if !a.allowed(&current) || a.read(&current).as_ref() != Some(&control) || !current.CurrentIsEnabled().ok()?.as_bool() || !a.is_active() {
                return Some(false);
            }
            Some(pattern.Invoke().is_ok())
        })
        .unwrap_or(false)
    }
}
