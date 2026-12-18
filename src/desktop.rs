//! 桌面执行原型：UI Automation 控件树与 SendInput 的耗时测量
//!
//! 对照组是 Opensky 的做法：在 PowerShell 里加载 .NET UIAutomationClient，用 CacheRequest 批量取属性。

use std::time::Instant;

use anyhow::Result;

use crate::metrics::{fmt_ms, percentile};

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

pub fn control_type_name(id: i32) -> &'static str {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        _ => "Other",
    }
}

#[derive(Debug, Clone)]
pub struct Control {
    pub name: String,
    pub control_type: i32,
    pub rect: (i32, i32, i32, i32),
    pub password: bool,
    pub offscreen: bool,
}

pub struct UiaArgs {
    pub delay_secs: u64,
    /// 按标题子串指定窗口；为空时取前台窗口
    pub window: Option<String>,
    pub repeat: usize,
    pub print: usize,
    pub powershell: bool,
}

#[cfg(windows)]
mod win {
    use super::*;
    use anyhow::Context;
    use windows::core::Interface;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED};
    use windows::Win32::UI::Accessibility::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_MOUSE, MOUSEEVENTF_MOVE, MOUSEINPUT};
    use windows::Win32::Foundation::{BOOL, LPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{EnumWindows, GetForegroundWindow, GetWindowTextW, IsWindowVisible};

    const UIA_E_TIMEOUT: i32 = 0x80131505u32 as i32;

    /// 把常见的 UIA 错误码翻译成人话
    pub fn explain(e: anyhow::Error) -> anyhow::Error {
        match e.downcast_ref::<windows::core::Error>() {
            Some(w) if w.code().0 == UIA_E_TIMEOUT => e.context("UIA 超时（2 秒）：目标窗口所在的应用没有及时响应"),
            _ => e,
        }
    }

    fn title_of(hwnd: HWND) -> String {
        let mut buf = [0u16; 256];
        let n = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        String::from_utf16_lossy(&buf[..n])
    }

    /// 找第一个标题包含 `needle` 的可见顶层窗口
    pub fn find_window(needle: &str) -> Option<(HWND, String)> {
        unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
            let state = &mut *(lp.0 as *mut (String, Option<(HWND, String)>));
            if IsWindowVisible(hwnd).as_bool() {
                let t = title_of(hwnd);
                if t.contains(state.0.as_str()) {
                    state.1 = Some((hwnd, t));
                    return BOOL(0);
                }
            }
            BOOL(1)
        }
        let mut state: (String, Option<(HWND, String)>) = (needle.to_string(), None);
        unsafe {
            let _ = EnumWindows(Some(cb), LPARAM(&mut state as *mut _ as isize));
        }
        state.1
    }

    pub struct Uia {
        uia: IUIAutomation,
        cache: IUIAutomationCacheRequest,
        condition: IUIAutomationCondition,
        exp: String,
    }

    fn to_control(e: &IUIAutomationElement) -> Control {
        unsafe {
            let password = e.CachedIsPassword().map(|b| b.as_bool()).unwrap_or(false);
            let r = e.CachedBoundingRectangle().unwrap_or_default();
            Control {
                // 密码框的名称也不读出
                name: if password { String::new() } else { e.CachedName().map(|b| b.to_string()).unwrap_or_default() },
                control_type: e.CachedControlType().map(|c| c.0).unwrap_or(0),
                rect: (r.left, r.top, r.right - r.left, r.bottom - r.top),
                password,
                offscreen: e.CachedIsOffscreen().map(|b| b.as_bool()).unwrap_or(false),
            }
        }
    }

    fn walk_cached(e: &IUIAutomationElement, out: &mut Vec<Control>) {
        out.push(to_control(e));
        unsafe {
            if let Ok(kids) = e.GetCachedChildren() {
                for i in 0..kids.Length().unwrap_or(0) {
                    if let Ok(k) = kids.GetElement(i) {
                        walk_cached(&k, out);
                    }
                }
            }
        }
    }

    impl Uia {
        /// 初始化 COM 与 UIA。连接超时和事务超时都设为 2 秒，避免某个应用的 provider 卡住整个进程。
        pub fn new() -> Result<Self> {
            unsafe {
                // 实验开关（第 0 阶段测量用）：RUSKY_UIA=findall,sta,v1,notimeout,raw,nopw,nooff,nomode,timing 的任意组合
                // 默认：MTA + CUIAutomation8 + 2 秒超时 + 一次取回整棵缓存子树
                let exp = std::env::var("RUSKY_UIA").unwrap_or_default();
                let apt = if exp.contains("sta") { COINIT_APARTMENTTHREADED } else { COINIT_MULTITHREADED };
                CoInitializeEx(None, apt).ok().context("初始化 COM 失败")?;
                let clsid = if exp.contains("v1") { &CUIAutomation } else { &CUIAutomation8 };
                let uia: IUIAutomation = CoCreateInstance(clsid, None, CLSCTX_INPROC_SERVER).context("创建 UI Automation 失败")?;
                if exp.contains("notimeout") {
                } else if let Ok(u2) = uia.cast::<IUIAutomation2>() {
                    let _ = u2.SetConnectionTimeout(2000);
                    let _ = u2.SetTransactionTimeout(2000);
                }
                let cache = uia.CreateCacheRequest()?;
                let mut props = vec![UIA_NamePropertyId, UIA_ControlTypePropertyId, UIA_BoundingRectanglePropertyId];
                if !exp.contains("nopw") {
                    props.push(UIA_IsPasswordPropertyId);
                }
                if !exp.contains("nooff") {
                    props.push(UIA_IsOffscreenPropertyId);
                }
                for p in props {
                    cache.AddProperty(p)?;
                }
                let condition = if exp.contains("raw") { uia.RawViewCondition()? } else { uia.ControlViewCondition()? };
                if !exp.contains("findall") {
                    cache.SetTreeScope(TreeScope_Subtree)?;
                    cache.SetTreeFilter(&condition)?;
                }
                if exp.contains("nomode") {
                    cache.SetAutomationElementMode(AutomationElementMode_None)?;
                }
                Ok(Self { uia, cache, condition, exp })
            }
        }

        /// 读取窗口的整棵控件视图树（属性一次性批量取回）
        pub fn controls(&self, hwnd: HWND) -> Result<Vec<Control>> {
            unsafe {
                let t = Instant::now();
                let mut out = Vec::new();
                if !self.exp.contains("findall") {
                    // 一次调用把整棵子树连同属性取回，再在本地遍历缓存
                    let root = self.uia.ElementFromHandleBuildCache(hwnd, &self.cache)?;
                    if self.exp.contains("timing") {
                        eprintln!("  ElementFromHandleBuildCache：{:.1} ms", ms_since(t));
                    }
                    walk_cached(&root, &mut out);
                } else {
                    let root = self.uia.ElementFromHandle(hwnd)?;
                    let t1 = Instant::now();
                    let all = root.FindAllBuildCache(TreeScope_Subtree, &self.condition, &self.cache)?;
                    if self.exp.contains("timing") {
                        eprintln!("  ElementFromHandle：{:.1} ms，FindAllBuildCache：{:.1} ms", ms_since(t) - ms_since(t1), ms_since(t1));
                    }
                    for i in 0..all.Length()? {
                        out.push(to_control(&all.GetElement(i)?));
                    }
                }
                Ok(out)
            }
        }
    }

    pub fn foreground() -> (HWND, String) {
        let hwnd = unsafe { GetForegroundWindow() };
        (hwnd, title_of(hwnd))
    }

    pub fn hwnd_value(h: HWND) -> isize {
        h.0 as isize
    }

    /// 发送一次"原地不动"的相对鼠标移动（dx = dy = 0），不会改变任何东西
    pub fn send_noop_mouse_move() -> Result<()> {
        let input = INPUT {
            r#type: INPUT_MOUSE,
            Anonymous: INPUT_0 { mi: MOUSEINPUT { dx: 0, dy: 0, mouseData: 0, dwFlags: MOUSEEVENTF_MOVE, time: 0, dwExtraInfo: 0 } },
        };
        let n = unsafe { SendInput(&[input], std::mem::size_of::<INPUT>() as i32) };
        anyhow::ensure!(n == 1, "SendInput 被拒绝（可能被更高权限的窗口或安全软件拦截）");
        Ok(())
    }
}

#[cfg(windows)]
pub fn uia_probe(a: UiaArgs) -> Result<()> {
    let (hwnd, title) = match &a.window {
        Some(needle) => win::find_window(needle).ok_or_else(|| anyhow::anyhow!("找不到标题包含「{needle}」的可见窗口"))?,
        None => {
            eprintln!("{} 秒后读取前台窗口，请切换到要测的应用窗口……", a.delay_secs);
            std::thread::sleep(std::time::Duration::from_secs(a.delay_secs));
            win::foreground()
        }
    };
    println!("目标窗口：{title}（句柄 {}）", win::hwnd_value(hwnd));

    let t = Instant::now();
    let uia = win::Uia::new()?;
    let init_ms = ms_since(t);

    let mut times = Vec::new();
    let mut last = Vec::new();
    for _ in 0..a.repeat.max(1) {
        let t = Instant::now();
        last = uia.controls(hwnd).map_err(win::explain)?;
        times.push(ms_since(t));
    }

    println!("\n## Rust 原生 UIA");
    println!("初始化（COM + UIA）：{init_ms:.1} ms");
    println!("控件数：{}", last.len());
    println!("取整棵控件树：首次 {:.1} ms，p50 {}，p95 {}（共 {} 次）", times[0], fmt_ms(percentile(&times, 50.0)), fmt_ms(percentile(&times, 95.0)), times.len());
    let pw = last.iter().filter(|c| c.password).count();
    if pw > 0 {
        println!("密码框：{pw} 个（名称已隐去）");
    }
    for c in last.iter().filter(|c| !c.offscreen).take(a.print) {
        let (x, y, w, h) = c.rect;
        let name = if c.password { "（密码框）".to_string() } else { c.name.chars().take(40).collect() };
        println!("  {:<12} {:>5},{:<5} {:>4}x{:<4} {}", control_type_name(c.control_type), x, y, w, h, name);
    }

    if a.powershell {
        powershell_probe(win::hwnd_value(hwnd), a.repeat.max(1))?;
    }
    Ok(())
}

/// 用与 Opensky 相同的技术路线（PowerShell + .NET UIAutomationClient + CacheRequest）测同一个窗口
#[cfg(windows)]
fn powershell_probe(hwnd: isize, repeat: usize) -> Result<()> {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    let script = format!(
        r#"$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
$A = [System.Windows.Automation.AutomationElement]
$h = [IntPtr]::new({hwnd})
$cr = [System.Windows.Automation.CacheRequest]::new()
$cr.Add($A::NameProperty); $cr.Add($A::ControlTypeProperty); $cr.Add($A::BoundingRectangleProperty); $cr.Add($A::IsPasswordProperty); $cr.Add($A::IsOffscreenProperty)
$cond = [System.Windows.Automation.Automation]::ControlViewCondition
$sw = [Diagnostics.Stopwatch]::new()
for ($i = 0; $i -lt {repeat}; $i++) {{
  $sw.Restart()
  $d = $cr.Activate()
  try {{
    $root = $A::FromHandle($h)
    $all = $root.FindAll([System.Windows.Automation.TreeScope]::Subtree, $cond)
    foreach ($e in $all) {{ $null = $e.Cached.Name; $null = $e.Cached.BoundingRectangle }}
  }} finally {{ $d.Dispose() }}
  $sw.Stop()
  [Console]::Out.WriteLine(('{{0:F2}} {{1}}' -f $sw.Elapsed.TotalMilliseconds, $all.Count))
  [Console]::Out.Flush()
}}
"#
    );

    // 多行脚本不能走 `-Command -`（标准输入会被逐行执行），改用 UTF-16LE + Base64 的 -EncodedCommand
    let utf16: Vec<u8> = script.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    let t0 = Instant::now();
    let mut child = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &base64(&utf16)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("stdout");
    let mut first_line_ms = None;
    let mut times = Vec::new();
    let mut count = 0usize;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        let mut parts = line.split_whitespace();
        if let (Some(t), Some(n)) = (parts.next(), parts.next()) {
            if let (Ok(t), Ok(n)) = (t.parse::<f64>(), n.parse::<usize>()) {
                first_line_ms.get_or_insert_with(|| ms_since(t0));
                times.push(t);
                count = n;
            }
        }
    }
    let status = child.wait()?;
    if !status.success() || times.is_empty() {
        let mut err = String::new();
        if let Some(mut e) = child.stderr.take() {
            use std::io::Read;
            let _ = e.read_to_string(&mut err);
        }
        anyhow::bail!("PowerShell 对照组运行失败：{}", err.trim());
    }

    println!("\n## 对照组：PowerShell + .NET UIA（Opensky 的做法）");
    println!("冷启动（启动 PowerShell 到拿到第一次结果）：{}", fmt_ms(first_line_ms));
    println!("控件数：{count}");
    println!("取整棵控件树：首次 {:.1} ms，p50 {}，p95 {}（共 {} 次，进程已热）", times[0], fmt_ms(percentile(&times, 50.0)), fmt_ms(percentile(&times, 95.0)), times.len());
    Ok(())
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                out.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(windows)]
pub fn input_probe(repeat: usize) -> Result<()> {
    let mut times = Vec::with_capacity(repeat);
    for _ in 0..repeat.max(1) {
        let t = Instant::now();
        win::send_noop_mouse_move()?;
        times.push(t.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let us = |v: Option<f64>| v.map(|x| format!("{x:.1} µs")).unwrap_or_else(|| "-".into());
    println!("SendInput（原地鼠标移动，不改变任何东西）共 {} 次：p50 {}，p95 {}，最大 {}", times.len(), us(percentile(&times, 50.0)), us(percentile(&times, 95.0)), us(percentile(&times, 100.0)));
    Ok(())
}

#[cfg(not(windows))]
pub fn uia_probe(_: UiaArgs) -> Result<()> {
    anyhow::bail!("uia-probe 只支持 Windows")
}

#[cfg(not(windows))]
pub fn input_probe(_: usize) -> Result<()> {
    anyhow::bail!("input-probe 只支持 Windows")
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64_matches_rfc4648() {
        for (i, o) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(super::base64(i.as_bytes()), o);
        }
    }
}
