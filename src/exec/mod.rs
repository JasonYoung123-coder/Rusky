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
#[allow(dead_code)]
pub mod safety;
#[allow(dead_code)]
pub mod takeover;

#[cfg(windows)]
#[allow(dead_code)]
pub mod controls;
#[cfg(windows)]
pub mod native;
#[cfg(windows)]
pub mod run;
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

/// 即时指令：一句话（语音识别结果或打字）是不是固定说法。
/// 命中返回 { step, label }，step 可以直接交给 desktop.run；在鼠标位置点击会换算成主显示器上的 0–1000 坐标。
/// 认不出返回 { step: null }
pub fn command_match(params: &Value) -> anyhow::Result<Value> {
    let text = params.get("text").and_then(Value::as_str).unwrap_or("");
    if text.chars().count() > 2000 {
        return Ok(json!({ "step": null }));
    }
    let Some(mut c) = commands::matches(text) else { return Ok(json!({ "step": null })) };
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
pub fn controls_probe(delay: u64, repeat: usize) -> anyhow::Result<()> {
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
