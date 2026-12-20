//! 给外部 Agent（Claude Code、Codex，经 megaMaster 的 MCP 端点）用的桌面接口：看一眼（`desktop.agent.look`）和做几步（`desktop.agent.act`）。
//!
//! 和规划循环（task.rs）是同一个安全门控，只是"想下一步"的是外部 Agent，所以两次调用之间要记住状态：
//! - 每张截图有编号，动手时必须报上最新那张的编号：照着旧画面给的步骤不执行，直接回一张新的
//! - 同一个 Agent 的门控跨调用保留：上次没看到效果的动作，换一次调用再来也不会重复执行
//! - 第一步就要打字或按键时，前台窗口必须还是截图时的那个（人可能去终端里点了"允许使用工具"）
//! - 打字、按键前后只比对前台窗口那一块：Agent 自己的终端就在屏幕上滚动输出，不能因此判成"目标变了"
//! - 一律"每一步都问"，不看用户给自己的任务设的确认范围；打开程序也要问
//! - 被停止或不允许后不再附上新截图

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use super::guard::{Guard, GuardError, Signal, SETTLE_MS};
use super::safety::Step;
use super::{commands, frame, map, native, run, screen, Desktop};

/// 一次最多几步。和 megaMaster 给 Agent 的说明一致
const BATCH: usize = 8;
use crate::voice::Emit;

/// 隔了这么久没动静，就当作新的一轮：旧截图作废，重复记录清掉
const IDLE: Duration = Duration::from_secs(300);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LookParams {
    /// 哪个 Agent（megaMaster 按令牌认出来的，不是 Agent 自己报的）
    pub client: String,
    #[serde(default)]
    pub share_controls: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ActParams {
    pub client: String,
    /// 照着哪张截图给的步骤
    pub look: u64,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub share_controls: bool,
}

struct Session {
    client: String,
    guard: Guard<Desktop>,
    look: u64,
    window: isize,
    at: Instant,
}

static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static LOOKS: AtomicU64 = AtomicU64::new(1);

fn fail(error: impl Into<String>) -> Value {
    json!({ "ok": false, "done": 0, "error": error.into() })
}

/// 第一个会碰到桌面的动作是打字或按键：它会落到当前的前台窗口，所以要核对窗口没换
pub fn types_first(steps: &[Step]) -> bool {
    steps.iter().find(|s| !matches!(s.action.as_str(), "wait" | "label" | "box" | "line" | "point")).is_some_and(|s| matches!(s.action.as_str(), "type" | "press"))
}

/// Agent 给的 `point` 只有控件名字，换成门控认得的说法
pub fn prepare(mut steps: Vec<Step>) -> anyhow::Result<Vec<Step>> {
    if steps.len() > BATCH {
        anyhow::bail!("一次最多 {BATCH} 步，这次给了 {} 步", steps.len());
    }
    for s in steps.iter_mut().filter(|s| s.action == "point") {
        let name = s.text.as_deref().unwrap_or("").trim();
        if !name.is_empty() && map::point_target(name, "auto").is_none() {
            s.text = Some(format!("point to {name}"));
        }
    }
    commands::name_apps(&mut steps);
    run::validate(&steps)?;
    Ok(steps)
}

/// 取出这个 Agent 上次留下的状态；换了 Agent 或隔得太久就不要了
fn resume(client: &str) -> Option<Session> {
    SESSION.lock().unwrap().take().filter(|s| s.client == client && s.at.elapsed() < IDLE)
}

fn keep(mut s: Session) {
    s.at = Instant::now();
    *SESSION.lock().unwrap() = Some(s);
}

/// 截一张新图，记下编号和当时的前台窗口
fn see(s: &mut Session, share: bool) -> Option<Value> {
    // 不用门控里刚做完那一瞬间的画面：界面可能还没画完，Agent 会看到旧内容，下一步也会被判成"目标变了"
    s.guard.take_frame();
    let shot = screen::capture().map(Arc::new)?;
    s.window = native::foreground();
    let hints = s.guard.observe(Some(shot.clone()), share);
    // 控件位置以截图这一刻为准，不等到动手时再读
    s.guard.prepare();
    s.look = LOOKS.fetch_add(1, Ordering::SeqCst);
    Some(json!({
        "look": s.look,
        "image": frame::base64(&frame::png(&shot)),
        "width": shot.width,
        "height": shot.height,
        "app": native::front_app().map(|a| a.name),
        "hints": hints,
    }))
}

pub fn look(params: LookParams, emit: Emit) -> Value {
    let signal = Signal::default();
    let Some(_running) = run::register(signal.clone()) else {
        return fail("已有桌面任务在执行");
    };
    let mut s = resume(&params.client).unwrap_or_else(|| Session {
        client: params.client.clone(),
        guard: Guard::new(run::desktop("all", &emit)),
        look: 0,
        window: 0,
        at: Instant::now(),
    });
    s.guard.adopt(signal);
    match see(&mut s, params.share_controls) {
        Some(view) => {
            keep(s);
            json!({ "ok": true, "view": view })
        }
        None => fail("截图失败"),
    }
}

pub fn act(params: ActParams, emit: Emit) -> Value {
    let steps = match prepare(params.steps) {
        Ok(s) => s,
        Err(e) => return fail(e.to_string()),
    };
    let signal = Signal::default();
    let Some(_running) = run::register(signal.clone()) else {
        return fail("已有桌面任务在执行");
    };
    let Some(mut s) = resume(&params.client) else {
        return json!({ "ok": false, "done": 0, "stale": true, "error": "还没有看过屏幕，或者上一张截图太久了" });
    };
    s.guard.adopt(signal.clone());
    let again = |s: &mut Session, error: &str| {
        let view = see(s, params.share_controls);
        json!({ "ok": false, "done": 0, "stale": true, "error": error, "view": view })
    };
    if s.look != params.look {
        let r = again(&mut s, "这些步骤照的不是最新的截图");
        keep(s);
        return r;
    }
    if types_first(&steps) && native::foreground() != s.window {
        let r = again(&mut s, "前台窗口换了，打字和按键会落到别的窗口");
        keep(s);
        return r;
    }
    let Some(bounds) = screen::display_bounds() else {
        keep(s);
        return fail("读不到主显示器");
    };
    commands::reset();
    let total = steps.len();
    let mut marks = Vec::new();
    // 用过一次就作废：不管成没成，下一批都要照新的截图来
    s.look = 0;
    let mut out = match run::batch(&mut s.guard, &steps, bounds, true, &mut marks, &emit) {
        Ok(feedback) => json!({
            "ok": true,
            "done": feedback.len(),
            "skipped": total - feedback.len(),
            "feedback": feedback.iter().filter(|f| !f.is_empty()).cloned().collect::<Vec<_>>().join(" "),
            "unverified": s.guard.unverified,
        }),
        Err((i, e)) => {
            let (error, _) = run::failure(&s.guard, &e);
            json!({
                "ok": false,
                "done": i,
                "skipped": total - i,
                "error": error,
                "cancelled": signal.aborted(),
                "denied": e == GuardError::Cancelled && !signal.aborted(),
            })
        }
    };
    if out["cancelled"] != true && out["denied"] != true && !signal.aborted() {
        std::thread::sleep(Duration::from_millis(SETTLE_MS));
        if let Some(view) = see(&mut s, params.share_controls) {
            out["view"] = view;
        }
    }
    keep(s);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(action: &str, text: Option<&str>) -> Step {
        Step { action: action.into(), text: text.map(Into::into), ..Default::default() }
    }

    #[test]
    fn typing_first_needs_the_same_window() {
        assert!(types_first(&[s("type", Some("hi"))]));
        assert!(types_first(&[s("wait", None), s("press", Some("enter"))]));
        assert!(!types_first(&[s("open", Some("notepad")), s("type", Some("hi"))]));
        assert!(!types_first(&[Step { x: Some(1.0), y: Some(1.0), ..s("click", None) }, s("type", Some("hi"))]));
        assert!(!types_first(&[s("wait", None)]));
    }

    #[test]
    fn agent_steps_are_limited_and_point_takes_a_bare_name() {
        assert!(prepare(vec![s("wait", None); BATCH]).is_ok());
        assert!(prepare(vec![s("wait", None); BATCH + 1]).is_err());
        assert!(prepare(vec![]).is_err());
        assert!(prepare(vec![s("open", Some("cmd.exe"))]).is_err());
        assert_eq!(prepare(vec![s("open", Some("记事本"))]).unwrap()[0].text.as_deref(), Some("notepad"));
        let p = prepare(vec![s("point", Some("下一步"))]).unwrap();
        assert_eq!(map::point_target(p[0].text.as_deref().unwrap(), "auto").unwrap().label, "下一步");
        assert!(prepare(vec![s("point", Some(" "))]).is_err());
    }

    #[test]
    fn acting_without_a_screenshot_is_refused() {
        let quiet: Emit = Arc::new(|_: &str, _: Value| {});
        let r = act(ActParams { client: "nobody".into(), look: 1, steps: vec![s("wait", None)], share_controls: false }, quiet);
        assert_eq!((r["ok"].as_bool(), r["stale"].as_bool()), (Some(false), Some(true)));
    }
}
