//! 桌面执行层（第 2 阶段）：控件快照、安全规则、键鼠输入、人工接管检测。
//!
//! 安全规则与控件读取的设计移植自 Opensky（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors），
//! 原版用 PowerShell + .NET UIA 和 Node FFI，这里换成原生 Rust。
//!
//! 目前对外只开放只读能力（前台程序、控件快照）。会改变桌面状态的动作要等安全门控状态机和
//! megaMaster 的审批面板接好以后，经过逐步确认才会开放。

// 规则和输入驱动的大部分函数由下一步的安全门控状态机调用，现在只有测试和只读接口在用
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

use serde_json::{json, Value};

#[cfg(windows)]
static ACCESS: controls::Access = controls::Access::new();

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

/// 前台窗口的可点控件，换算成窗口内 0–1000 坐标。原始令牌留在本机，不返回。
pub fn snapshot() -> Value {
    #[cfg(windows)]
    {
        let app = native::front_app();
        match ACCESS.snapshot() {
            Some(view) => {
                let items = map::control_map(Some(&view.snapshot), view.bounds);
                json!({
                    "app": app,
                    "ms": view.ms,
                    "bounds": view.bounds,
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
    let items = map::control_map(Some(&view.snapshot), view.bounds);
    let fmt: Vec<String> = times.iter().map(|t| format!("{t:.0}")).collect();
    println!(
        "窗口 {}×{}，读到 {} 个可点控件，给模型 {} 个；每次耗时（毫秒）：{}",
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
