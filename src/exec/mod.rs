//! 桌面执行层（第 2 阶段）：控件快照、安全规则、键鼠输入、人工接管检测。
//!
//! 安全规则与控件读取的设计移植自 Opensky（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors），
//! 原版用 PowerShell + .NET UIA 和 Node FFI，这里换成原生 Rust。
//!
//! 会改变桌面状态的动作只经 desktop.run 执行：每一步过安全门控，需要确认的问 megaMaster 的审批小窗。
//! 即时指令（commands.rs）只负责把一句话认成一步动作，执行走同一条路。

// 规则和输入驱动的大部分函数由下一步的安全门控状态机调用，现在只有测试和只读接口在用
pub mod commands;
#[allow(dead_code)]
pub mod frame;
#[allow(dead_code)]
pub mod guard;
#[allow(dead_code)]
pub mod keys;
#[allow(dead_code)]
pub mod map;
pub mod paint;
#[allow(dead_code)]
pub mod safety;
#[allow(dead_code)]
pub mod takeover;

#[cfg(windows)]
pub mod agent;
#[cfg(windows)]
#[allow(dead_code)]
pub mod controls;
#[cfg(windows)]
pub mod native;
#[cfg(windows)]
pub mod overlay;
#[cfg(windows)]
pub mod run;
#[allow(dead_code)]
pub mod apps;
#[allow(dead_code)]
pub mod drag;
#[allow(dead_code)]
pub mod sketch;
#[allow(dead_code)]
pub mod talk;
#[cfg(windows)]
pub mod task;
#[cfg(windows)]
#[allow(dead_code)]
pub mod screen;

use serde_json::{json, Value};

#[cfg(windows)]
static ACCESS: controls::Access = controls::Access::new();

/// 执行桌面任务（每一步过安全门控，需要确认时推 desktop.proposal 等人回答）
pub fn run_desktop(params: Value, emit: crate::voice::Emit) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        let params: run::RunParams = serde_json::from_value(params).map_err(|e| anyhow::anyhow!("任务格式不对：{e}"))?;
        Ok(run::run(params, emit))
    }
    #[cfg(not(windows))]
    {
        let _ = (params, emit);
        anyhow::bail!("只支持 Windows")
    }
}

/// 规划任务：截图交给模型，模型给出的步骤逐批过安全门控执行，直到模型用文字回答（最多 20 轮）
pub fn run_task(params: Value, emit: crate::voice::Emit, data_dir: &std::path::Path) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        let params: task::TaskParams = serde_json::from_value(params).map_err(|e| anyhow::anyhow!("任务格式不对：{e}"))?;
        Ok(task::task(params, emit, data_dir))
    }
    #[cfg(not(windows))]
    {
        let _ = (params, emit, data_dir);
        anyhow::bail!("只支持 Windows")
    }
}

/// 外部 Agent 看一眼屏幕：截图、编号、前台程序，开了"分享控件"时附控件提示
pub fn agent_look(params: Value, emit: crate::voice::Emit) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        let params: agent::LookParams = serde_json::from_value(params).map_err(|e| anyhow::anyhow!("参数不对：{e}"))?;
        Ok(agent::look(params, emit))
    }
    #[cfg(not(windows))]
    {
        let _ = (params, emit);
        anyhow::bail!("只支持 Windows")
    }
}

/// 外部 Agent 照着最新的截图做几步，每一步过安全门控；做完附上新截图
pub fn agent_act(params: Value, emit: crate::voice::Emit) -> anyhow::Result<Value> {
    #[cfg(windows)]
    {
        let params: agent::ActParams = serde_json::from_value(params).map_err(|e| anyhow::anyhow!("步骤格式不对：{e}"))?;
        Ok(agent::act(params, emit))
    }
    #[cfg(not(windows))]
    {
        let _ = (params, emit);
        anyhow::bail!("只支持 Windows")
    }
}

/// 即时指令：一句话（语音识别结果或打字）是不是固定说法。
/// 命中返回 { step, label }，step 可以直接交给 desktop.run；在鼠标位置点击会换算成主显示器上的 0–1000 坐标。
/// 认不出返回 { step: null }
pub fn command_match(params: &Value) -> anyhow::Result<Value> {
    let text = params.get("text").and_then(Value::as_str).unwrap_or("");
    if text.chars().count() > 2000 {
        return Ok(json!({ "step": null }));
    }
    let Some(mut c) = commands::matches(text) else { return Ok(json!({ "step": null })) };
    #[cfg(windows)]
    {
        let what = c.step.text.clone().unwrap_or_default();
        match c.step.action.as_str() {
            "numbers" if what == "show" => {
                return Ok(match show_numbers() {
                    Ok(n) => json!({ "step": null, "label": c.label, "done": true, "hint": format!("给 {n} 个控件编了号，20 秒内说“点击编号 几”") }),
                    Err(e) => json!({ "step": null, "label": c.label, "error": e }),
                });
            }
            "numbers" => {
                hide_numbers();
                return Ok(json!({ "step": null, "label": c.label, "done": true }));
            }
            "pick" => {
                return Ok(match pick_number(what.parse().unwrap_or(0)) {
                    Ok((step, label)) => json!({ "step": step, "label": label, "review": true }),
                    Err(e) => json!({ "step": null, "label": c.label, "error": e }),
                });
            }
            _ if c.step.is_click() && c.step.x.is_none() && numbers_active() => {
                return Ok(json!({ "step": null, "label": c.label, "error": "编号显示中：请说“点击编号 几”，或者“隐藏编号”" }));
            }
            // 说了别的指令，编号就作废
            _ => hide_numbers(),
        }
    }
    if c.step.is_click() && c.step.x.is_none() {
        #[cfg(windows)]
        {
            let (Some(p), Some(d)) = (native::cursor(), screen::display_bounds()) else {
                return Ok(json!({ "step": null, "label": c.label, "error": "读不到鼠标位置" }));
            };
            let (x, y) = ((p.x - d.x) * 1000.0 / d.width, (p.y - d.y) * 1000.0 / d.height);
            if !(0.0..1000.0).contains(&x) || !(0.0..1000.0).contains(&y) {
                return Ok(json!({ "step": null, "label": c.label, "error": "鼠标不在主显示器上" }));
            }
            c.step.x = Some(x);
            c.step.y = Some(y);
        }
        #[cfg(not(windows))]
        return Ok(json!({ "step": null, "label": c.label, "error": "只支持 Windows" }));
    }
    Ok(json!({ "step": c.step, "label": c.label }))
}

/// 审批面板的回答
pub fn answer(params: &Value) -> anyhow::Result<Value> {
    let id = params.get("id").and_then(Value::as_u64).ok_or_else(|| anyhow::anyhow!("缺少问题编号"))?;
    let allow = params.get("allow").and_then(Value::as_bool).unwrap_or(false);
    #[cfg(windows)]
    {
        Ok(json!({ "accepted": run::answer(id, allow) }))
    }
    #[cfg(not(windows))]
    {
        let _ = (id, allow);
        Ok(json!({ "accepted": false }))
    }
}

/// 停止正在执行的桌面任务
pub fn cancel() -> Value {
    #[cfg(windows)]
    {
        json!({ "cancelled": run::cancel() })
    }
    #[cfg(not(windows))]
    {
        json!({ "cancelled": false })
    }
}

/// 前台窗口属于哪个进程
pub fn front_pid() -> Option<u32> {
    #[cfg(windows)]
    {
        native::foreground_pid()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// 前台程序（只有可执行文件名）
pub fn front() -> Value {
    #[cfg(windows)]
    {
        json!(native::front_app())
    }
    #[cfg(not(windows))]
    {
        Value::Null
    }
}

/// 前台窗口的可点控件，换算成主显示器画面上的 0–1000 坐标（和截图、模型看到的画面同一坐标系）。
/// 只收完整落在主显示器里的控件。原始令牌留在本机，不返回。
pub fn snapshot() -> Value {
    #[cfg(windows)]
    {
        let app = native::front_app();
        let Some(display) = screen::display_bounds() else {
            return json!({ "app": app, "controls": null, "error": "读不到主显示器" });
        };
        match ACCESS.snapshot() {
            Some(view) => {
                let items = map::control_map(Some(&view.snapshot), display);
                json!({
                    "app": app,
                    "ms": view.ms,
                    "display": display,
                    "window": view.bounds,
                    "controls": items.iter().map(|i| json!({ "role": i.role, "name": i.name, "x": i.x, "y": i.y })).collect::<Vec<_>>(),
                    "hints": map::hints(&items),
                })
            }
            None => json!({ "app": app, "controls": null, "error": "读不到前台窗口的控件（可能是 Rusky 自己、桌面、锁屏、密码框，或应用没有响应）" }),
        }
    }
    #[cfg(not(windows))]
    {
        json!({ "controls": null, "error": "只支持 Windows" })
    }
}

/// 命令行：等几秒后读前台窗口，打印控件和耗时
#[cfg(windows)]
pub fn controls_probe(delay: u64, repeat: usize, press: Option<String>) -> anyhow::Result<()> {
    if delay > 0 {
        eprintln!("{delay} 秒后读取前台窗口，请切换到要测的应用窗口……");
        std::thread::sleep(std::time::Duration::from_secs(delay));
    }
    let app = native::front_app();
    println!("前台程序：{}", app.as_ref().map(|a| a.id.as_str()).unwrap_or("（未知）"));
    let mut times = Vec::new();
    let mut last = None;
    for _ in 0..repeat.max(1) {
        let t = std::time::Instant::now();
        let view = ACCESS.snapshot();
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        last = view;
    }
    let Some(view) = last else {
        anyhow::bail!("读不到前台窗口的控件（可能是桌面、锁屏、Rusky 自己，或应用没有响应）");
    };
    let display = screen::display_bounds().ok_or_else(|| anyhow::anyhow!("读不到主显示器"))?;
    let items = map::control_map(Some(&view.snapshot), display);
    let fmt: Vec<String> = times.iter().map(|t| format!("{t:.0}")).collect();
    println!(
        "窗口 {}×{}，读到 {} 个可点控件，给模型 {} 个（坐标按主显示器画面 0–1000）；每次耗时（毫秒）：{}",
        view.bounds.width,
        view.bounds.height,
        view.snapshot.controls.len(),
        items.len(),
        fmt.join(" / ")
    );
    for i in &items {
        let cost = safety::named(Some(&i.name)).map(|k| format!("  ← 需确认：{k}")).unwrap_or_default();
        println!("  [{:>4},{:>4}] {:<8} {}{cost}", i.x, i.y, i.role, i.name);
    }
    if let Some(name) = press {
        // 和 Opensky 的 press 同一件事：核对窗口和目标没变，再原生 Invoke
        let mut times = Vec::new();
        for _ in 0..repeat.max(1) {
            let t = std::time::Instant::now();
            let view = ACCESS.snapshot().ok_or_else(|| anyhow::anyhow!("读不到前台窗口的控件"))?;
            let read = t.elapsed().as_secs_f64() * 1000.0;
            let c = view.snapshot.controls.iter().find(|c| c.name == name).ok_or_else(|| anyhow::anyhow!("前台窗口里没有叫这个名字的按钮"))?;
            let t2 = std::time::Instant::now();
            let ok = ACCESS.press(&view.snapshot.window, c, || true);
            let pressed = t2.elapsed().as_secs_f64() * 1000.0;
            if !ok {
                anyhow::bail!("没有按下");
            }
            times.push(format!("{read:.0}+{pressed:.1}"));
            std::thread::sleep(std::time::Duration::from_millis(150));
        }
        println!("按下「{name}」{} 次，每次 读控件树+核对并按下（毫秒）：{}", times.len(), times.join(" / "));
    }
    Ok(())
}

/// 真实桌面：控件读取、截图、前台程序都来自本机，审批交给调用方
#[cfg(windows)]
pub struct Desktop {
    pub approver: Box<dyn Fn(&guard::Proposal) -> bool + Send>,
    pub mode: guard::ReviewMode,
}

#[cfg(windows)]
impl guard::Host for Desktop {
    fn bounds(&self) -> Option<map::Bounds> {
        screen::display_bounds()
    }
    fn snapshot(&self) -> Option<map::Snapshot> {
        ACCESS.snapshot().map(|v| v.snapshot)
    }
    fn matches(&self, window: &str, control: &map::Control) -> bool {
        ACCESS.matches(window, control)
    }
    fn press(&self, window: &str, control: &map::Control) -> bool {
        // 人正在打字就不按
        ACCESS.press(window, control, || !takeover::typing(&native::held))
    }
    fn read(&self) -> Option<std::sync::Arc<frame::Frame>> {
        screen::capture().map(std::sync::Arc::new)
    }
    fn front(&self) -> Option<safety::App> {
        native::front_app()
    }
    fn approve(&self, proposal: &guard::Proposal) -> bool {
        (self.approver)(proposal)
    }
    fn review_mode(&self) -> guard::ReviewMode {
        self.mode
    }
    fn patch_matches(&self, old: &frame::Frame, current: &frame::Frame, step: &safety::Step) -> bool {
        if step.aims() {
            return frame::patch_matches(old, current, step);
        }
        // 打字、按键只比对前台窗口那一块：别的窗口、任务栏、megaMaster 自己的进度文字一直在变，
        // 比整张画面会次次误判成"目标变了"。窗口有没有换另外按句柄核对
        // 打开程序不落在任何窗口上，没有目标可比
        if step.action == "open" {
            return true;
        }
        let part = screen::display_bounds().zip(native::foreground_rect()).and_then(|(d, w)| frame::area(old, d, w));
        part.is_some_and(|p| frame::area_matches(old, current, p))
    }
    fn path_unchanged(&self, old: &frame::Frame, current: &frame::Frame, step: &safety::Step) -> bool {
        frame::path_matches(old, current, step)
    }
    fn settles(&self) -> bool {
        true
    }
    fn show_label(&self, label: &str, x: i64, y: i64) {
        overlay::show(vec![overlay::Mark::Label { x: x as f64, y: y as f64, text: label.into() }]);
    }
}

// ---------------- 编号（"显示编号" / "点击编号 2" / "隐藏编号"） ----------------

/// 显示中的编号：对应的控件和过期时间。点一次就作废，过期也作废
#[cfg(windows)]
static NUMBERS: std::sync::Mutex<Option<(Vec<map::Item>, std::time::Instant)>> = std::sync::Mutex::new(None);

#[cfg(windows)]
fn numbers_active() -> bool {
    matches!(&*NUMBERS.lock().unwrap(), Some((_, until)) if std::time::Instant::now() < *until)
}

#[cfg(windows)]
fn hide_numbers() {
    if NUMBERS.lock().unwrap().take().is_some() {
        overlay::clear();
    }
}

/// 给前台窗口里的可点控件编号并显示在浮层上，返回编了几个
#[cfg(windows)]
fn show_numbers() -> Result<usize, String> {
    hide_numbers();
    if !overlay::available() {
        return Err("这台电脑不支持浮层（需要 Windows 10 2004 或更新版本）".into());
    }
    let display = screen::display_bounds().ok_or("读不到主显示器")?;
    let view = ACCESS.snapshot().ok_or("读不到前台窗口的控件")?;
    let items = map::control_map(Some(&view.snapshot), display);
    let placed = paint::layout_numbers(&items, (display.width as f32, display.height as f32), 14.0 * overlay::scale());
    if placed.is_empty() {
        return Err("前台窗口里没有可以编号的控件".into());
    }
    let points = placed.iter().map(|(p, _)| *p).collect();
    let targets: Vec<map::Item> = placed.iter().map(|(_, i)| (*i).clone()).collect();
    let n = targets.len();
    *NUMBERS.lock().unwrap() = Some((targets, std::time::Instant::now() + overlay::NUMBER_LIFETIME));
    overlay::show(vec![overlay::Mark::Numbers(points)]);
    Ok(n)
}

/// 选中一个编号：编号列表随即作废，返回要点击的一步（一定要人确认）
#[cfg(windows)]
fn pick_number(n: usize) -> Result<(safety::Step, String), String> {
    let taken = NUMBERS.lock().unwrap().take();
    overlay::clear();
    let (targets, until) = taken.ok_or("没有显示中的编号：请先说“显示编号”")?;
    if std::time::Instant::now() >= until {
        return Err("编号已经过期：请重新说“显示编号”".into());
    }
    let item = n.checked_sub(1).and_then(|i| targets.get(i)).ok_or("没有这个编号：请重新说“显示编号”")?;
    let step = safety::Step { action: "click".into(), x: Some(item.x as f64), y: Some(item.y as f64), ..Default::default() };
    Ok((step, format!("点击编号 {n}「{}」", item.name)))
}

/// 命令行：截图计时，并检查静止画面连续两帧是否一致（门控靠它判断"有没有效果"）
#[cfg(windows)]
pub fn screen_probe(repeat: usize, save: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    let display = screen::display_bounds().ok_or_else(|| anyhow::anyhow!("读不到主显示器"))?;
    let mut times = Vec::new();
    let mut frames = Vec::new();
    for _ in 0..repeat.max(2) {
        let t = std::time::Instant::now();
        let f = screen::capture().ok_or_else(|| anyhow::anyhow!("截图失败"))?;
        times.push(t.elapsed().as_secs_f64() * 1000.0);
        frames.push(f);
    }
    let first = &frames[0];
    let fmt: Vec<String> = times.iter().map(|t| format!("{t:.0}")).collect();
    println!(
        "主显示器 {}×{}（物理像素），截图缩到 {}×{}；每次耗时（毫秒）：{}",
        display.width, display.height, first.width, first.height, fmt.join(" / ")
    );
    let whole = safety::Step { action: "press".into(), text: Some("enter".into()), ..Default::default() };
    let same = frames.windows(2).filter(|w| w[0] == w[1]).count();
    let close = frames.windows(2).filter(|w| frame::patch_matches(&w[0], &w[1], &whole)).count();
    println!("相邻两帧：像素完全相同 {same}/{n}，整帧比对判为未变 {close}/{n}", n = frames.len() - 1);
    if let Some(path) = save {
        screen::save_bmp(first, &path)?;
        println!("已保存：{}", path.display());
    }
    Ok(())
}

/// 命令行：浮层自检。把示例标记合成到当前截图上存成 PNG（看外观），再真正显示几秒，
/// 期间连截几帧和显示前比较，确认浮层不进截图
#[cfg(windows)]
pub fn overlay_probe(seconds: u64, save: Option<std::path::PathBuf>) -> anyhow::Result<()> {
    use overlay::Mark;
    let display = screen::display_bounds().ok_or_else(|| anyhow::anyhow!("读不到主显示器"))?;
    let marks = vec![
        Mark::Label { x: 500.0, y: 400.0, text: "看这里：Rusky 浮层".into() },
        Mark::Label { x: 120.0, y: 20.0, text: "靠近顶部时放到下面".into() },
        Mark::Box { x: 600.0, y: 600.0, w: 200.0, h: 120.0, text: Some("框和说明文字".into()) },
        Mark::Line { x: 150.0, y: 650.0, w: 300.0, h: 150.0, text: None },
        Mark::Numbers(vec![(display.width as f32 * 0.2, display.height as f32 * 0.5), (display.width as f32 * 0.25, display.height as f32 * 0.5)]),
    ];
    if let Some(path) = save {
        let canvas = overlay::paint_scene(&marks, display);
        let mut f = screen::capture().ok_or_else(|| anyhow::anyhow!("截图失败"))?;
        // 按截图的缩放取浮层上对应的像素，做"源在上"合成（画布是预乘过的）
        for y in 0..f.height {
            for x in 0..f.width {
                let cx = (x as u64 * canvas.width as u64 / f.width as u64) as u32;
                let cy = (y as u64 * canvas.height as u64 / f.height as u64) as u32;
                let i = ((cy * canvas.width + cx) * 4) as usize;
                let (src, a) = (&canvas.px[i..i + 4], canvas.px[i + 3] as u32);
                let j = ((y * f.width + x) * 4) as usize;
                for k in 0..3 {
                    f.bgra[j + k] = (src[k] as u32 + f.bgra[j + k] as u32 * (255 - a) / 255).min(255) as u8;
                }
            }
        }
        std::fs::write(&path, frame::png(&f))?;
        println!("预览已保存：{}", path.display());
    }
    let before = screen::capture().ok_or_else(|| anyhow::anyhow!("截图失败"))?;
    overlay::show(marks);
    if !overlay::available() {
        anyhow::bail!("浮层建不起来：这台电脑可能不支持排除出截图（需要 Windows 10 2004 或更新版本）");
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    println!("浮层窗口显示中：{}，持续 {seconds} 秒", if overlay::visible() { "是" } else { "否" });
    // 只比对标记所在的那几块：屏幕别处有时钟、动画在变，不能拿整帧比
    let at = |x: f64, y: f64| safety::Step { action: "click".into(), x: Some(x), y: Some(y), ..Default::default() };
    let spots = [at(500.0, 370.0), at(700.0, 600.0), at(300.0, 725.0)];
    let mut same = 0;
    for i in 0..5 {
        let now = screen::capture().ok_or_else(|| anyhow::anyhow!("截图失败"))?;
        if spots.iter().all(|s| frame::patch_matches(&before, &now, s)) {
            same += 1;
        }
        if i == 2 {
            if let Ok(dir) = std::env::var("RUSKY_OVERLAY_DURING") {
                std::fs::write(dir, frame::png(&now))?;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    println!("显示期间截图 5 次，标签、框、线所在位置和显示前判为相同：{same}/5（全相同说明浮层不进截图）");
    std::thread::sleep(std::time::Duration::from_secs(seconds.saturating_sub(1)));
    overlay::clear();
    std::thread::sleep(std::time::Duration::from_millis(200));
    println!("已收起：{}", if overlay::visible() { "否" } else { "是" });
    Ok(())
}

#[cfg(all(test, windows))]
mod live {
    //! 在真实桌面上跑门控。需要先打开测试窗口并放到前台（见 README），手动运行：
    //! cargo test live_guard -- --ignored --nocapture
    use std::sync::{Arc, Mutex};

    use super::guard::{Guard, GuardError, Host, ReviewMode};
    use super::*;

    #[test]
    #[ignore]
    fn live_guard_on_the_test_window() {
        let front = native::front_app().map(|a| a.id).unwrap_or_default();
        assert_eq!(front, "powershell.exe", "请把 Rusky 测试窗口放到前台");
        let asked: Arc<Mutex<Vec<(String, Option<&'static str>, bool)>>> = Arc::default();
        let log = asked.clone();
        let desktop = Desktop {
            approver: Box::new(move |p| {
                let name = p.item.as_ref().map(|i| i.name.clone()).unwrap_or_default();
                log.lock().unwrap().push((name.clone(), p.kind, p.hand));
                // 只允许无害的"下一步"
                name == "下一步"
            }),
            mode: ReviewMode::All,
        };
        let mut g = Guard::new(desktop);
        let t = std::time::Instant::now();
        let hints = g.observe(screen::capture().map(Arc::new), true);
        println!("observe + 控件提示：{:.0} ms\n{hints}", t.elapsed().as_secs_f64() * 1000.0);
        let items = g.host.snapshot().map(|s| map::control_map(Some(&s), screen::display_bounds().unwrap())).unwrap();
        let find = |name: &str| items.iter().find(|i| i.name == name).cloned().unwrap();
        let next = find("下一步");
        let click = safety::Step { action: "click".into(), x: Some(next.x as f64), y: Some(next.y as f64), ..Default::default() };
        let mut ok = |_| Ok(());

        let t = std::time::Instant::now();
        let before = g.before(&click, &mut ok, false).unwrap();
        println!("before（核对 + 原生按下）：{:.0} ms", t.elapsed().as_secs_f64() * 1000.0);
        assert!(before.pressed);
        std::thread::sleep(std::time::Duration::from_millis(55));
        let t = std::time::Instant::now();
        let feedback = g.after(&click, false).unwrap();
        println!("after（截图比对）：{:.0} ms → {feedback}", t.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(feedback, guard::CHANGED);

        // 删除按钮：要问、要亲手确认；这里拒绝，绝不能按下去
        g.observe(screen::capture().map(Arc::new), false);
        let delete = find("删除文件");
        let step = safety::Step { action: "click".into(), x: Some(delete.x as f64), y: Some(delete.y as f64), ..Default::default() };
        assert_eq!(g.before(&step, &mut ok, false).unwrap_err(), GuardError::Cancelled);
        let asked = asked.lock().unwrap();
        println!("问过：{asked:?}");
        assert_eq!(asked.last().unwrap(), &("删除文件".to_string(), Some("delete"), true));
    }
}
