//! 桌面任务执行器：按步执行，每一步都经过安全门控；需要确认时把问题推给 megaMaster 的审批面板，等人回答。
//!
//! - 同一时间只跑一个任务；`desktop.cancel`（面板上的"停止"）立刻作废正在等的问题和后面的步骤
//! - 问题 24 秒没人回答就当作不允许
//! - 只认 megaMaster 转来的回答；回答对不上正在等的问题就丢掉

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use super::frame::{base64, crop, png, region};
use super::guard::{Guard, GuardError, Proposal, ReviewMode, Signal};
use super::map::Bounds;
use super::safety::Step;
use super::apps::{self, App};
use super::takeover::{self, point, Pause, Point};
use super::talk;
use crate::hotkey;
use super::overlay::{self, Mark};
use super::{commands, drag, keys, safety, sketch, native, screen, Desktop};
use crate::voice::Emit;

pub const ANSWER_WAIT: Duration = Duration::from_secs(24);
pub const MAX_STEPS: usize = 20;
/// 画完一幅图给模型的话：不说清楚它会一直涂改
pub const DRAWN: &str = "The whole sketch was drawn with the current tool and color. If the picture is recognizable, finish now with one sentence.";

static CURRENT: Mutex<Option<Signal>> = Mutex::new(None);
static PENDING: LazyLock<Mutex<HashMap<u64, mpsc::Sender<bool>>>> = LazyLock::new(Default::default);
static NEXT: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunParams {
    pub steps: Vec<Step>,
    /// all / clicks / matters / never，认不出的当作 all
    #[serde(default)]
    pub mode: String,
    /// 保存的工作流：不管 mode 是什么都要问
    #[serde(default)]
    pub require_review: bool,
    /// 即时指令：成功的滚动会记下方向，供"再滚动一点"接着用
    #[serde(default)]
    pub instant: bool,
}

/// 只接受这几种动作，坐标是主显示器画面上的 0–1000
pub fn validate(steps: &[Step]) -> Result<()> {
    if steps.is_empty() || steps.len() > MAX_STEPS {
        bail!("一次要给 1–{MAX_STEPS} 步");
    }
    for (i, s) in steps.iter().enumerate() {
        let n = i + 1;
        let inside = |v: Option<f64>| v.is_none_or(|v| v.is_finite() && (0.0..1000.0).contains(&v));
        if !inside(s.x) || !inside(s.y) {
            bail!("第 {n} 步的坐标要在 0–1000 之间");
        }
        let text = s.text.as_deref().unwrap_or("");
        match s.action.as_str() {
            "click" | "double_click" | "right_click" => {
                if s.x.is_none() || s.y.is_none() {
                    bail!("第 {n} 步点击缺少位置");
                }
            }
            "drag" => {
                let path = s.path.as_deref().unwrap_or(&[]);
                if path.len() < 2 || path.len() > drag::POINTS {
                    bail!("第 {n} 步：拖动要给 2–{} 个点", drag::POINTS);
                }
                if !path.iter().flatten().all(|v| inside(Some(*v))) {
                    bail!("第 {n} 步：拖动经过的点要在 0–1000 之间");
                }
            }
            "sketch" => {
                let (Some(x), Some(y), Some(w), Some(h)) = (s.x, s.y, s.w, s.h) else { bail!("第 {n} 步：画图要有 x、y、w、h") };
                if !(w >= 20.0 && h >= 20.0) {
                    bail!("第 {n} 步：画图的 w 和 h 至少要 20");
                }
                // 模型常把宽高当成像素写，要说清楚超了多少它才改得对
                if x + w > 1000.0 || y + h > 1000.0 {
                    bail!(
                        "第 {n} 步：x+w={:.0}、y+h={:.0}，都不能超过 1000。这里的单位不是像素，整个屏幕的宽和高各算 1000；在 x={x:.0}、y={y:.0} 处 w 最多 {:.0}、h 最多 {:.0}，还要留在画布里面",
                        x + w, y + h, 1000.0 - x, 1000.0 - y
                    );
                }
                sketch::strokes(text).map_err(|e| anyhow::anyhow!("第 {n} 步：{e}"))?;
            }
            "press" => {
                keys::parse_chord(text).map_err(|e| anyhow::anyhow!("第 {n} 步：{e}"))?;
            }
            "type" => {
                if text.is_empty() || text.chars().count() > 2000 {
                    bail!("第 {n} 步要输入的文字要在 1–2000 字之间");
                }
            }
            "scroll" => {
                if !s.dy.is_some_and(|d| d.is_finite() && d != 0.0 && d.abs() <= 20.0) {
                    bail!("第 {n} 步滚动的格数要在 -20–20 之间且不为 0");
                }
            }
            "open" => {
                if commands::open_target(text).is_none() && apps::get(text).is_none() {
                    bail!("第 {n} 步：{}", apps::why_not(text));
                }
            }
            "label" => {
                if s.x.is_none() || s.y.is_none() || text.trim().is_empty() || text.chars().count() > 200 {
                    bail!("第 {n} 步：标注要有位置和 1–200 字的文字");
                }
            }
            "box" | "line" => {
                let ok = |v: Option<f64>| v.is_some_and(|v| v.is_finite() && v > 0.0);
                if s.x.is_none() || s.y.is_none() || !ok(s.w) || !ok(s.h) || s.x.unwrap() + s.w.unwrap() > 1000.0 || s.y.unwrap() + s.h.unwrap() > 1000.0 {
                    bail!("第 {n} 步：框和线要有位置和不超出画面的大小");
                }
                if text.chars().count() > 200 {
                    bail!("第 {n} 步：说明最多 200 字");
                }
            }
            "point" => {
                if text.trim().is_empty() || text.chars().count() > 160 {
                    bail!("第 {n} 步：要指出的控件名字要在 1–160 字之间");
                }
            }
            "wait" => {}
            other => bail!("第 {n} 步：不支持的动作 {other}"),
        }
    }
    Ok(())
}

/// 面板上的回答。找不到对应的问题（已超时、已取消）返回 false
pub fn answer(id: u64, allow: bool) -> bool {
    PENDING.lock().unwrap().get(&id).is_some_and(|tx| tx.send(allow).is_ok())
}

/// 停止正在执行的任务（连同浮层上的标记）
pub fn cancel() -> bool {
    overlay::clear();
    CURRENT.lock().unwrap().as_ref().map(|s| s.abort()).is_some()
}

/// 给审批面板的问题：动作、目标、风险、程序、要发出去的原话，点击还附上目标附近的截图和标记
pub fn describe(id: u64, p: &Proposal) -> Value {
    let mut v = json!({
        "id": id,
        "action": p.step.action,
        "text": p.step.text,
        "dy": p.step.dy,
        "kind": p.kind,
        "hand": p.hand,
        "app": p.app,
        "words": p.words,
        "target": p.item.as_ref().map(|i| json!({ "name": i.name, "role": i.role })),
        "waitMs": ANSWER_WAIT.as_millis() as u64,
    });
    if let (true, Some(sx), Some(sy)) = (p.step.is_click(), p.step.x, p.step.y) {
        let f = &p.frame;
        let (x, y, w, h) = region(f, &p.step);
        let picture = crop(f, x, y, w, h);
        let px = |v: f64, size: u32| ((v * size as f64 / 1000.0).round() as i64).min(size as i64 - 1);
        let (mw, mh) = p.item.as_ref().map(|i| (i.w * f.width as f64 / 1000.0, i.h * f.height as f64 / 1000.0)).unwrap_or((0.0, 0.0));
        v["picture"] = json!(format!("data:image/png;base64,{}", base64(&png(&picture))));
        v["marker"] = json!({
            "x": px(sx, f.width) - x as i64,
            "y": px(sy, f.height) - y as i64,
            "w": mw.round(),
            "h": mh.round(),
            "width": picture.width,
            "height": picture.height,
        });
    }
    v
}

fn ask(emit: &Emit, p: &Proposal) -> bool {
    let id = NEXT.fetch_add(1, Ordering::SeqCst);
    let (tx, rx) = mpsc::channel();
    PENDING.lock().unwrap().insert(id, tx);
    emit("desktop.proposal", describe(id, p));
    let mut deadline = Instant::now() + ANSWER_WAIT;
    let allowed = loop {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(a) => break a,
            // 说了新的话：这个问题作废
            Err(RecvTimeoutError::Timeout) if talk::said() => break false,
            Err(RecvTimeoutError::Timeout) if !p.signal.aborted() && Instant::now() < deadline => {}
            // 正在说话（可能就是在说"允许"）：等他说完
            Err(RecvTimeoutError::Timeout) if !p.signal.aborted() && !talk::quiet() => deadline = Instant::now() + Duration::from_secs(1),
            Err(_) => break false,
        }
    };
    PENDING.lock().unwrap().remove(&id);
    emit("desktop.closed", json!({ "id": id, "allowed": allowed }));
    allowed
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// 人一按键就让路。按着说话热键不算接管：等他说完，说了新的话就不再照旧的步骤做
fn hands_off(_after_review: bool) -> Result<(), Pause> {
    loop {
        while !talk::quiet() {
            if hotkey::chord() {
                return Err(Pause::TookControl);
            }
            if CURRENT.lock().unwrap().as_ref().is_some_and(Signal::aborted) {
                return Err(Pause::Stopped);
            }
            sleep(30);
        }
        if talk::said() {
            return Err(Pause::Spoke);
        }
        if !takeover::typing(&native::held) {
            return Ok(());
        }
        // 刚好在这一瞬间按下了说话热键：回去等
        if !hotkey::held() {
            return Err(Pause::TookControl);
        }
    }
}

fn failed(e: anyhow::Error) -> GuardError {
    GuardError::Takeover(Pause::Failed(e.to_string()))
}

/// 窗口出来并且画完了吗：前台换成了新窗口，而且它连续两次截图没有变化
fn opened(changed: bool, still: bool, waited: Duration, patience: Duration) -> bool {
    // 程序本来就在前台、或者没能到前台时，等不到"换窗口"，等够了也算
    still && (changed || waited >= patience)
}

/// 打开程序后等它的窗口出来、画稳，最多 4 秒；开始菜单里的程序启动慢，最多 8 秒。太早截图的话，模型会照着半成品画面给步骤，接着就会被判成"目标变了"
fn wait_opened(from: isize, app: Option<&App>, signal: &Signal) {
    let (patience, most) = if app.is_some() { (Duration::from_secs(5), Duration::from_secs(8)) } else { (Duration::from_millis(1800), Duration::from_secs(4)) };
    let mut raised = false;
    let own = || app.and_then(|a| a.exe.as_deref()).is_some_and(|exe| native::front_app().is_some_and(|f| f.id.eq_ignore_ascii_case(exe)));
    let t = Instant::now();
    sleep(400);
    let mut last = (native::foreground(), super::screen::capture());
    while t.elapsed() < most && !signal.aborted() {
        sleep(150);
        // 窗口出来了却被压在后面（Windows 不让后台启动的程序抢前台）：带到前面来，后面的步骤才会落在它上面
        if let Some(app) = app.filter(|_| !raised && native::foreground() == from && !own() && t.elapsed() > Duration::from_millis(900)) {
            raised = native::bring_front(|title, exe| app.owns(title, exe));
        }
        let now = (native::foreground(), super::screen::capture());
        let still = last.0 == now.0 && match (&last.1, &now.1) {
            (Some(a), Some(b)) => super::screen::display_bounds()
                .zip(native::foreground_rect())
                .and_then(|(d, w)| super::frame::area(a, d, w))
                .is_some_and(|part| super::frame::area_matches(a, b, part)),
            _ => false,
        };
        if opened(now.0 != from || own(), still, t.elapsed(), patience) {
            return;
        }
        last = now;
    }
}

/// 屏幕上看不到的是哪几笔
fn not_drawn(routes: &[Vec<Point>], bounds: Bounds) -> Vec<usize> {
    let Some(shot) = screen::capture() else { return Vec::new() };
    let back = |p: &Point| [(p.x - bounds.x) * 1000.0 / bounds.width, (p.y - bounds.y) * 1000.0 / bounds.height];
    (0..routes.len()).filter(|i| !super::frame::line_seen(&shot, &routes[*i].iter().map(back).collect::<Vec<_>>())).collect()
}

fn step(g: &mut Guard<Desktop>, s: &Step, more: bool, bounds: Bounds, require_review: bool, marks: &mut Vec<Mark>) -> Result<String, GuardError> {
    // 标记只画在浮层上，不碰桌面，不用过门控；同一个任务里的标记叠在一起显示
    let mark = match s.action.as_str() {
        "label" => Some(Mark::Label { x: s.x.unwrap_or(500.0), y: s.y.unwrap_or(400.0), text: s.text.clone().unwrap_or_default() }),
        "box" => Some(Mark::Box { x: s.x.unwrap_or(0.0), y: s.y.unwrap_or(0.0), w: s.w.unwrap_or(0.0), h: s.h.unwrap_or(0.0), text: s.text.clone() }),
        "line" => Some(Mark::Line { x: s.x.unwrap_or(0.0), y: s.y.unwrap_or(0.0), w: s.w.unwrap_or(0.0), h: s.h.unwrap_or(0.0), text: s.text.clone() }),
        _ => None,
    };
    if let Some(m) = mark {
        if !overlay::available() {
            return Err(failed(anyhow::anyhow!("这台电脑不支持浮层（需要 Windows 10 2004 或更新版本）")));
        }
        marks.push(m);
        overlay::show(marks.clone());
        return Ok(String::new());
    }
    if s.action == "point" {
        if !g.point(s.text.as_deref().unwrap_or(""), "auto") {
            return Err(failed(anyhow::anyhow!("前台窗口里找不到唯一叫这个名字的按钮")));
        }
        return Ok(String::new());
    }
    let at = |v: f64, origin: f64, size: f64| origin + (v * size / 1000.0).round().min(size - 1.0);
    let place = |p: [f64; 2]| Point { x: at(p[0], bounds.x, bounds.width), y: at(p[1], bounds.y, bounds.height) };
    // 画图：先算出每一笔在屏幕上的位置，经过的范围记成 path
    let drawn: Vec<Vec<Point>> = if s.action == "sketch" {
        let area = place([s.x.unwrap_or(0.0), s.y.unwrap_or(0.0)]);
        let size = (s.w.unwrap_or(0.0) * bounds.width / 1000.0, s.h.unwrap_or(0.0) * bounds.height / 1000.0);
        sketch::fit(&sketch::strokes(s.text.as_deref().unwrap_or("")).map_err(failed)?, (area.x, area.y, size.0, size.1))
    } else {
        Vec::new()
    };
    let extent;
    let s = if let Some(first) = drawn.first().map(|d| d[0]) {
        let back = |p: Point| [(p.x - bounds.x) * 1000.0 / bounds.width, (p.y - bounds.y) * 1000.0 / bounds.height];
        let edge = |pick: fn(f64, f64) -> f64, from: f64| drawn.iter().flatten().fold(point(from, from), |a, p| point(pick(a.x, p.x), pick(a.y, p.y)));
        extent = Step { path: Some(vec![back(first), back(edge(f64::min, f64::MAX)), back(edge(f64::max, f64::MIN))]), ..s.clone() };
        &extent
    } else {
        s
    };
    // 拖动的起点当作它的位置：点中什么、附近变没变都看这里
    let aimed;
    let s = match s.path.as_deref() {
        Some(path @ [first, _, ..]) if s.drags() => {
            let files = path.iter().copied().any(|p| native::app_at(place(p)).is_some_and(|id| safety::moves_files(&id)));
            let cheap = matches!(s.effect.as_deref(), None | Some("none" | "agree"));
            aimed = Step { x: Some(first[0]), y: Some(first[1]), effect: if files && cheap { Some("move".into()) } else { s.effect.clone() }, ..s.clone() };
            &aimed
        }
        _ => s,
    };
    // 按键必须发到确认之前的那个窗口
    let target = matches!(s.action.as_str(), "type" | "press").then(native::foreground);
    let same_window = || if target == Some(native::foreground()) { Ok(()) } else { Err(GuardError::TargetChanged) };
    let before = g.before(s, &mut hands_off, require_review)?;
    if before.pressed {
        sleep(55);
        return g.after(s, more);
    }
    let text = s.text.as_deref().unwrap_or("");
    match s.action.as_str() {
        "click" | "double_click" | "right_click" => {
            let p = place([s.x.unwrap_or(0.0), s.y.unwrap_or(0.0)]);
            native::move_to(p).map_err(failed)?;
            sleep(15);
            g.recheck(&before, s)?;
            hands_off(false)?;
            let now = native::cursor().ok_or(GuardError::Takeover(Pause::PointerMoved))?;
            if takeover::moved_during_action(None, p, now) {
                return Err(Pause::PointerMoved.into());
            }
            native::click(s.action == "right_click", if s.action == "double_click" { 2 } else { 1 }).map_err(failed)?;
        }
        "drag" | "sketch" => {
            let curve = s.curve == Some(true);
            let lines = if s.action == "sketch" { drawn } else { vec![s.path.iter().flatten().map(|p| place(*p)).collect()] };
            let edge = |p: Point| Point { x: p.x.clamp(bounds.x, bounds.x + bounds.width - 1.0), y: p.y.clamp(bounds.y, bounds.y + bounds.height - 1.0) };
            let signal = g.signal();
            let mut owner = None;
            let routes: Vec<Vec<Point>> = lines.iter().map(|l| drag::route(l, curve).into_iter().map(edge).collect()).collect();
            // 画完看一遍，没画上的补一次：画图软件刚换过工具时，会吞掉紧接着的第一笔
            let mut todo: Vec<usize> = (0..routes.len()).collect();
            let mut again = s.action == "sketch";
            let mut i = 0;
            while i < todo.len() {
                let route = &routes[todo[i]];
                native::move_to(route[0]).map_err(failed)?;
                sleep(15);
                if i == 0 {
                    g.recheck(&before, s)?;
                } else if native::app_at(route[0]) != owner {
                    // 画到一半，别的窗口盖了上来
                    return Err(Pause::TargetChanged.into());
                }
                hands_off(false)?;
                owner = native::app_at(route[0]);
                // 按着鼠标时不等人把话说完，先把这一笔画完
                native::drag(route, &mut || {
                    if signal.aborted() {
                        Err(Pause::Stopped)
                    } else if hotkey::chord() || (takeover::typing(&native::held) && !hotkey::held()) {
                        Err(Pause::TookControl)
                    } else {
                        Ok(())
                    }
                })?;
                i += 1;
                if i == todo.len() && again {
                    again = false;
                    sleep(150);
                    let missing = not_drawn(&routes, bounds);
                    // 一笔都认不出来，多半是粗画笔或颜色和底色一样，重画也没用；只有一两笔时才值得再试
                    if missing.len() < routes.len() || routes.len() <= 2 {
                        todo.extend(missing);
                    }
                }
            }
        }
        "press" => {
            same_window()?;
            hands_off(false)?;
            native::press(text).map_err(failed)?;
        }
        "type" => {
            same_window()?;
            takeover::type_text(text, &mut native::Typist, &mut || hands_off(false), &mut sleep, target)?;
            g.wrote(text);
        }
        "scroll" => {
            hands_off(false)?;
            native::scroll((s.dy.unwrap_or(0.0) * 120.0).round() as i32).map_err(failed)?;
        }
        "open" => {
            hands_off(false)?;
            let from = native::foreground();
            native::allow_front();
            if let Some((target, args)) = commands::open_target(text) {
                native::open(target, args).map_err(failed)?;
                wait_opened(from, None, &g.signal());
            } else {
                let app = apps::get(text).ok_or_else(|| failed(anyhow::anyhow!("开始菜单里没有 {text} 了")))?;
                apps::launch(&app).map_err(failed)?;
                wait_opened(from, Some(&app), &g.signal());
            }
        }
        _ => {
            sleep(400);
            return Ok(String::new());
        }
    }
    sleep(55);
    let seen = g.after(s, more)?;
    Ok(if s.action == "sketch" && !g.unverified { format!("{seen} {DRAWN}") } else { seen })
}

/// 正在执行的任务的登记。离开作用域时撤销
pub(super) struct Running;

impl Drop for Running {
    fn drop(&mut self) {
        *CURRENT.lock().unwrap() = None;
    }
}

/// 同一时间只能有一个任务（步骤任务和规划任务都算）
pub(super) fn register(signal: Signal) -> Option<Running> {
    let mut current = CURRENT.lock().unwrap();
    if current.is_some() {
        return None;
    }
    *current = Some(signal);
    Some(Running)
}

/// 真实桌面：要确认的动作推给 megaMaster 的审批面板
pub(super) fn desktop(mode: &str, emit: &Emit) -> Desktop {
    let em = emit.clone();
    Desktop { approver: Box::new(move |p| ask(&em, p)), mode: ReviewMode::parse(mode) }
}

/// 执行一批步骤，返回每一步给模型的反馈；画面没变（unverified）时跳过这批剩下的。
/// 出错时返回已完成的步数和错误
pub(super) fn batch(g: &mut Guard<Desktop>, steps: &[Step], bounds: Bounds, require_review: bool, marks: &mut Vec<Mark>, emit: &Emit) -> Result<Vec<String>, (usize, GuardError)> {
    let total = steps.len();
    let mut feedback = Vec::new();
    for (i, s) in steps.iter().enumerate() {
        emit("desktop.step", json!({ "index": i, "total": total, "action": s.action }));
        match step(g, s, i + 1 < total, bounds, require_review, marks) {
            Ok(text) => {
                feedback.push(text);
                if g.unverified {
                    break;
                }
            }
            Err(e) => return Err((i, e)),
        }
    }
    Ok(feedback)
}

/// 出错时报给 megaMaster 的话：停止按钮会让正在等的问题以"不允许"结束，这里按停止报告
pub(super) fn failure(g: &Guard<Desktop>, e: &GuardError) -> (String, bool) {
    let error = if g.signal().aborted() { "已停止".to_string() } else { e.to_string() };
    (error, *e == GuardError::Aborted || *e == GuardError::Cancelled || g.signal().aborted())
}

/// 执行一个桌面任务。结果里 `feedback` 是每一步给模型的反馈
pub fn run(params: RunParams, emit: Emit) -> Value {
    if let Err(e) = validate(&params.steps) {
        return json!({ "ok": false, "done": 0, "error": e.to_string() });
    }
    let mut g = Guard::new(desktop(&params.mode, &emit));
    let Some(_running) = register(g.signal()) else {
        return json!({ "ok": false, "done": 0, "error": "已有桌面任务在执行" });
    };
    // 任何新任务都让"再滚动一点"作废，只有即时滚动成功后才重新记下方向
    commands::reset();
    let Some(bounds) = screen::display_bounds() else {
        return json!({ "ok": false, "done": 0, "error": "读不到主显示器" });
    };
    g.observe(screen::capture().map(Arc::new), false);
    let total = params.steps.len();
    let mut marks = Vec::new();
    let feedback = match batch(&mut g, &params.steps, bounds, params.require_review, &mut marks, &emit) {
        Ok(f) => f,
        Err((i, e)) => {
            let (error, cancelled) = failure(&g, &e);
            return json!({ "ok": false, "done": i, "skipped": total - i, "error": error, "cancelled": cancelled });
        }
    };
    if params.instant && total == 1 && feedback.len() == 1 {
        commands::completed(&params.steps[0]);
    }
    json!({ "ok": true, "done": feedback.len(), "skipped": total - feedback.len(), "feedback": feedback, "unverified": g.unverified })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(action: &str) -> Step {
        Step { action: action.into(), ..Default::default() }
    }

    #[test]
    fn an_opened_window_is_ready_once_it_is_still() {
        let ms = Duration::from_millis;
        assert!(opened(true, true, ms(600), ms(1800)));
        assert!(!opened(true, false, ms(600), ms(1800)));
        assert!(!opened(false, true, ms(600), ms(1800)));
        assert!(opened(false, true, ms(1800), ms(1800)));
    }

    #[test]
    fn only_known_well_formed_steps_run() {
        assert!(validate(&[]).is_err());
        assert!(validate(&vec![s("wait"); MAX_STEPS + 1]).is_err());
        assert!(validate(&[s("click")]).is_err());
        assert!(validate(&[Step { x: Some(500.0), y: Some(1000.0), ..s("click") }]).is_err());
        assert!(validate(&[Step { x: Some(500.0), y: Some(f64::NAN), ..s("click") }]).is_err());
        assert!(validate(&[Step { x: Some(0.0), y: Some(999.0), ..s("double_click") }]).is_ok());
        assert!(validate(&[Step { text: Some("ctrl+".into()), ..s("press") }]).is_err());
        assert!(validate(&[Step { text: Some("ctrl+shift+t".into()), ..s("press") }]).is_ok());
        assert!(validate(&[s("type")]).is_err());
        assert!(validate(&[Step { text: Some("你好".into()), ..s("type") }]).is_ok());
        assert!(validate(&[Step { dy: Some(0.0), ..s("scroll") }]).is_err());
        assert!(validate(&[Step { dy: Some(-3.0), ..s("scroll") }]).is_ok());
        assert!(validate(&[Step { text: Some("calculator".into()), ..s("open") }]).is_ok());
        assert!(validate(&[Step { text: Some("cmd.exe".into()), ..s("open") }]).is_err());
        assert!(validate(&[Step { x: Some(500.0), y: Some(400.0), text: Some("看这里".into()), ..s("label") }]).is_ok());
        assert!(validate(&[Step { x: Some(500.0), y: Some(400.0), ..s("label") }]).is_err());
        assert!(validate(&[Step { x: Some(100.0), y: Some(100.0), w: Some(200.0), h: Some(50.0), ..s("box") }]).is_ok());
        assert!(validate(&[Step { x: Some(900.0), y: Some(100.0), w: Some(200.0), h: Some(50.0), ..s("box") }]).is_err());
        assert!(validate(&[Step { x: Some(100.0), y: Some(100.0), w: Some(0.0), h: Some(50.0), ..s("line") }]).is_err());
        assert!(validate(&[Step { text: Some("指出静音按钮".into()), ..s("point") }]).is_ok());
        for bad in ["open", "record", "copy_region", "drag", "numbers", "pick", ""] {
            assert!(validate(&[s(bad)]).is_err(), "{bad}");
        }
    }

    #[test]
    fn answers_only_reach_a_question_that_is_waiting() {
        assert!(!answer(987_654, true));
        let (tx, rx) = mpsc::channel();
        PENDING.lock().unwrap().insert(987_655, tx);
        assert!(answer(987_655, false));
        assert_eq!(rx.recv().unwrap(), false);
        PENDING.lock().unwrap().remove(&987_655);
        assert!(!answer(987_655, true));
    }

    #[test]
    fn a_click_question_carries_a_picture_and_marker() {
        use super::super::frame::solid;
        let p = Proposal {
            step: Step { x: Some(500.0), y: Some(500.0), ..s("click") },
            item: None,
            frame: Arc::new(solid(1000, 500, 128)),
            kind: Some("unknown"),
            app: None,
            words: String::new(),
            hand: true,
            signal: Signal::default(),
        };
        let v = describe(7, &p);
        assert!(v["picture"].as_str().unwrap().starts_with("data:image/png;base64,iVBORw0KGgo"));
        assert_eq!(v["marker"], json!({ "x": 120, "y": 54, "w": 0.0, "h": 0.0, "width": 240, "height": 108 }));
        let typed = describe(8, &Proposal { step: Step { text: Some("hi".into()), ..s("type") }, ..p });
        assert!(typed.get("picture").is_none());
        assert_eq!(typed["text"], "hi");
    }
}
