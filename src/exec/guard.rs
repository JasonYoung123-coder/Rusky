//! 安全门控状态机：每一步会改变桌面的动作，执行前后都要经过这里。
//!
//! - 执行前（[`Guard::before`]）：找出点中的控件；没效果的动作不准重复；按风险决定要不要问人；
//!   人答应以后，再核对前台程序、引用的文字所在窗口、目标附近的画面都没变，才放行。
//!   正中按钮的点击改用原生 Invoke，不动鼠标。
//! - 真正点下去之前（[`Guard::recheck`]）：再核对一次控件和画面。
//! - 执行后（[`Guard::after`]）：看画面有没有变。没变就记下这一步，后面的动作全部跳过，等新的画面。
//!
//! 移植自 Opensky 的 app/controls/guard.js（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。
//! 原版是异步的（Promise + AbortController），这里改成同步调用，取消用可以跨线程触发的 [`Signal`]。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use thiserror::Error;

use super::frame::{patch_matches, path_matches, Frame};
use super::map::{control_map, find_label, hints, hit, point_target, Bounds, Control, Item, Snapshot};
use super::safety::{cost, mutates, needs_hand, needs_review, repeats, signature, App, Signature, Step};
use super::takeover::Pause;

// 这些反馈是给模型看的，与控件提示一样用英文
pub const UNCERTAIN: &str = "No visible change. Inspect the next image. Do not repeat this input or assume it worked.";
pub const UNCERTAIN_CLICK: &str =
    "No visible change near the click. Inspect the new image for effects elsewhere. Do not repeat the click or assume it worked.";
pub const CHANGED: &str = "The screen changed. Check the result in the new image before continuing.";
/// 动作做完后等这么久，界面一般就画完了
pub const SETTLE_MS: u64 = 200;
pub const SKIPPED: &str = " Remaining actions were skipped.";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum GuardError {
    #[error("已取消")]
    Aborted,
    #[error("你没有允许这一步，已取消")]
    Cancelled,
    #[error("已暂停：目标变了，请重新发起")]
    TargetChanged,
    #[error("已暂停：等新的画面")]
    WaitingForScreen,
    #[error("已暂停：这一步上次没有看到效果，不再重复")]
    NoEffect,
    #[error("已暂停：无法确认按钮是否按下，没有补发第二次点击")]
    PressUnconfirmed,
    #[error("已暂停：读不到当前画面")]
    NoScreen,
    #[error(transparent)]
    Takeover(#[from] Pause),
}

/// 问人的范围（megaMaster 设置里的"动作确认"）。只能由人改，认不出的值一律当作"全部都问"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReviewMode {
    #[default]
    All,
    Clicks,
    Matters,
    Never,
}

impl ReviewMode {
    pub fn parse(value: &str) -> Self {
        match value {
            "clicks" => Self::Clicks,
            "matters" => Self::Matters,
            "never" => Self::Never,
            _ => Self::All,
        }
    }
}

/// 取消开关：停止按钮、新的请求都会触发它，任何线程都能调用
#[derive(Debug, Clone, Default)]
pub struct Signal(Arc<AtomicBool>);

impl Signal {
    pub fn abort(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
    pub fn aborted(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
    fn check(&self) -> Result<(), GuardError> {
        if self.aborted() {
            Err(GuardError::Aborted)
        } else {
            Ok(())
        }
    }
}

/// 交给审批界面的问题。`words` 是刚在同一个窗口里打的字（点"发送"时让人看清要发出去什么）。
#[derive(Debug, Clone)]
pub struct Proposal {
    pub step: Step,
    pub item: Option<Item>,
    pub frame: Arc<Frame>,
    pub kind: Option<&'static str>,
    pub app: Option<App>,
    pub words: String,
    /// 必须亲手确认（不能用语音"允许"代替）
    pub hand: bool,
    pub signal: Signal,
}

/// 门控需要的外部能力：桌面、截图、审批。测试时全部换成假的。
pub trait Host {
    /// 画面在屏幕上的位置（物理像素），控件坐标按它换成 0–1000
    fn bounds(&self) -> Option<Bounds>;
    fn snapshot(&self) -> Option<Snapshot>;
    fn matches(&self, window: &str, control: &Control) -> bool;
    /// 原生按下按钮。结果不确定时返回 false
    fn press(&self, window: &str, control: &Control) -> bool;
    /// 丢掉控件读取线程里的状态
    fn close(&self) {}
    fn read(&self) -> Option<Arc<Frame>>;
    fn front(&self) -> Option<App>;
    /// 问人。界面要同时盯着 `proposal.signal`，被取消就收起
    fn approve(&self, proposal: &Proposal) -> bool;
    fn show_label(&self, _label: &str, _x: i64, _y: i64) {}
    fn review_mode(&self) -> ReviewMode {
        ReviewMode::All
    }
    fn delay(&self, ms: u64) {
        std::thread::sleep(Duration::from_millis(ms));
    }
    fn now_ms(&self) -> f64 {
        static START: LazyLock<Instant> = LazyLock::new(Instant::now);
        START.elapsed().as_secs_f64() * 1000.0
    }
    fn patch_matches(&self, old: &Frame, current: &Frame, step: &Step) -> bool {
        patch_matches(old, current, step)
    }
    /// 拖动经过的地方还和原来一样吗
    fn path_unchanged(&self, old: &Frame, current: &Frame, step: &Step) -> bool {
        path_matches(old, current, step)
    }
    /// 同一批里接着打字、按键前，先等界面画完再取一张画面当基准，而不是用上一步刚做完那一瞬间的
    fn settles(&self) -> bool {
        false
    }
}

/// [`Guard::before`] 的结果
#[derive(Debug, Clone, Default)]
pub struct Before {
    /// 问人时看到的画面，真正点击前用它再比一次
    pub frame: Option<Arc<Frame>>,
    /// 点中的控件（窗口令牌、控件），真正点击前再核对一次
    pub target: Option<(String, Control)>,
    /// 已经用原生 Invoke 按下了，不要再点
    pub pressed: bool,
}

struct Observation {
    frame: Arc<Frame>,
    /// 控件地图，第一次用到时才读
    map: Option<Vec<Item>>,
    /// 来自 observe（新一轮看屏幕），而不是上一步执行后的画面
    observed: bool,
}

#[derive(Clone)]
struct Typed {
    app: String,
    window: String,
    text: String,
    at: f64,
}

fn center_button(step: &Step, item: &Item) -> bool {
    step.action == "click"
        && item.role == "button"
        && step.x.is_some_and(|x| (x - item.x as f64).abs() <= 1.0)
        && step.y.is_some_and(|y| (y - item.y as f64).abs() <= 1.0)
}

pub struct Guard<H: Host> {
    pub host: H,
    signal: Signal,
    observation: Option<Observation>,
    retry: Option<Signature>,
    attempt: Option<Signature>,
    cached: Option<(Arc<Frame>, f64)>,
    /// 上一步没看到效果
    pub unverified: bool,
    pub unverified_click: bool,
    /// 这次请求里打过的字（只记一次；打了两次就不再引用，免得只显示半句话）
    typed: Option<Typed>,
    typed_before: bool,
    /// 最近一次读控件时的窗口令牌
    looked: String,
}

impl<H: Host> Guard<H> {
    pub fn new(host: H) -> Self {
        Self {
            host,
            signal: Signal::default(),
            observation: None,
            retry: None,
            attempt: None,
            cached: None,
            unverified: false,
            unverified_click: false,
            typed: None,
            typed_before: false,
            looked: String::new(),
        }
    }

    /// 当前请求的取消开关
    pub fn signal(&self) -> Signal {
        self.signal.clone()
    }

    /// 换一个取消开关，其他状态都留着（外部 Agent 的多次调用共用一个门控）
    pub fn adopt(&mut self, signal: Signal) {
        self.signal = signal;
    }

    /// 新请求或停止：取消进行中的审批和核对，忘掉上一次的画面、重复记录和打过的字
    pub fn reset(&mut self, keep_access: bool) {
        self.signal.abort();
        self.signal = Signal::default();
        if !keep_access {
            self.host.close();
        }
        self.observation = None;
        self.retry = None;
        self.cached = None;
        self.attempt = None;
        self.unverified = false;
        self.unverified_click = false;
        self.typed = None;
        self.typed_before = false;
    }

    fn asks(&self, step: &Step, kind: Option<&str>) -> bool {
        match self.host.review_mode() {
            ReviewMode::Never => false,
            // 只在出错会付款、发送、删除、移动、录制时问
            ReviewMode::Matters => kind.is_some(),
            ReviewMode::Clicks => step.aims(),
            ReviewMode::All => true,
        }
    }

    fn map(&mut self) -> Vec<Item> {
        let bounds = self.host.bounds();
        let snapshot = if bounds.is_some() { self.host.snapshot() } else { None };
        self.looked = snapshot.as_ref().map(|s| s.window.clone()).unwrap_or_default();
        bounds.map(|b| control_map(snapshot.as_ref(), b)).unwrap_or_default()
    }

    fn observation_map(&mut self) -> Vec<Item> {
        if let Some(map) = self.observation.as_ref().and_then(|o| o.map.clone()) {
            return map;
        }
        let map = self.map();
        if let Some(o) = self.observation.as_mut() {
            o.map = Some(map.clone());
        }
        map
    }

    /// 趁模型思考时先把当前画面的控件读好
    pub fn prepare(&mut self) {
        self.observation_map();
    }

    /// 记下刚打的字和所在窗口，之后点"发送"时把原话给人看
    pub fn wrote(&mut self, text: &str) {
        let app = self.host.front();
        let again = self.typed_before;
        self.typed_before = true;
        self.typed = None;
        let Some(app) = app else { return };
        if again {
            return;
        }
        if !self.observation.as_ref().is_some_and(|o| o.map.is_some()) {
            self.observation_map();
        }
        self.typed = Some(Typed { app: app.id, window: self.looked.clone(), text: text.to_string(), at: self.host.now_ms() });
    }

    /// 问人之前再看一眼：人可能已经切到同一程序的另一个窗口
    fn written(&mut self, app: Option<&App>, item: Option<&Item>) -> String {
        let (Some(last), Some(app)) = (self.typed.clone(), app) else { return String::new() };
        if last.app != app.id || self.host.now_ms() - last.at >= 300_000.0 {
            return String::new();
        }
        if self.in_window(&last.window, item) {
            last.text
        } else {
            String::new()
        }
    }

    fn in_window(&mut self, window: &str, item: Option<&Item>) -> bool {
        if window.is_empty() {
            return false;
        }
        if let Some(i) = item {
            return i.window == window && self.host.matches(&i.window, &i.control);
        }
        self.map();
        self.looked == window
    }

    /// "指出某某按钮"：本机找到唯一的控件并标出来，不经过模型，也绝不按下
    pub fn point(&mut self, text: &str, language: &str) -> bool {
        let Some(target) = point_target(text, language) else { return false };
        let signal = self.signal.clone();
        let items = self.map();
        let Some(item) = find_label(&items, &target) else { return false };
        if signal.aborted() || !self.host.matches(&item.window, &item.control) || signal.aborted() {
            return false;
        }
        self.host.show_label(&target.label, item.x, item.y);
        true
    }

    /// 新一轮看屏幕。`share` 为真时返回给模型的控件提示（需要人同意分享控件名）
    pub fn observe(&mut self, frame: Option<Arc<Frame>>, share: bool) -> String {
        let Some(frame) = frame else {
            self.observation = None;
            self.host.close();
            return String::new();
        };
        self.observation = Some(Observation { frame, map: None, observed: true });
        if !share {
            return String::new();
        }
        let map = self.observation_map();
        hints(&map)
    }

    /// 上一步执行后刚截的画面（180 毫秒内有效），省一次截图
    pub fn take_frame(&mut self) -> Option<Arc<Frame>> {
        let (frame, at) = self.cached.take()?;
        (self.host.now_ms() - at < 180.0).then_some(frame)
    }

    /// 执行前的检查。`check(after_review)` 检查人有没有接管键盘鼠标。
    /// `require_review` 用于保存的工作流：不管设置成什么都要问。
    pub fn before(&mut self, step: &Step, check: &mut dyn FnMut(bool) -> Result<(), Pause>, require_review: bool) -> Result<Before, GuardError> {
        let signal = self.signal.clone();
        self.cached = None;
        signal.check()?;
        if self.unverified && !self.observation.as_ref().is_some_and(|o| o.observed) && mutates(step) {
            return Err(GuardError::WaitingForScreen);
        }
        let click = step.is_click();
        let item = match (step.aims(), step.x, step.y, self.observation.is_some()) {
            (true, Some(x), Some(y), true) => hit(&self.observation_map(), x, y).cloned(),
            _ => None,
        };
        signal.check()?;
        if mutates(step) {
            let attempt = signature(step, item.as_ref().map(|i| (i.window.as_str(), i.control.id.as_str())));
            let again = repeats(&attempt, self.retry.as_ref());
            self.attempt = Some(attempt);
            if again {
                return Err(GuardError::NoEffect);
            }
        }
        // 打开固定的程序平时不问；要求每步都看的（保存的工作流、外部 Agent）才问
        let review = needs_review(step) || (require_review && step.action == "open");
        if !click && !review {
            return Ok(Before::default());
        }
        check(false)?;
        // 点击仍然和上一步之后的画面比（目标就在那张画面上）；只有不看位置的动作才换基准
        if !click && self.host.settles() && self.observation.as_ref().is_some_and(|o| !o.observed) {
            self.host.delay(SETTLE_MS);
            let now = self.host.read();
            if let (Some(o), Some(now)) = (self.observation.as_mut(), now) {
                o.frame = now;
            }
        }
        let frame = match &self.observation {
            Some(o) => Some(o.frame.clone()),
            None => self.host.read(),
        };
        signal.check()?;
        let frame = frame.ok_or(GuardError::TargetChanged)?;
        if self.observation.is_none() {
            self.observation = Some(Observation { frame: frame.clone(), map: None, observed: false });
        }
        let app = if review { self.host.front() } else { None };
        let kind = if review { cost(step, item.as_ref().map(|i| i.name.as_str()), app.as_ref()) } else { None };
        if review && (require_review || self.asks(step, kind)) {
            let typed_window = self.typed.as_ref().map(|t| t.window.clone()).unwrap_or_default();
            let words = self.written(app.as_ref(), item.as_ref());
            signal.check()?;
            let proposal = Proposal {
                step: step.clone(),
                item: item.clone(),
                frame: frame.clone(),
                kind,
                app: app.clone(),
                words: words.clone(),
                hand: needs_hand(step, kind, item.is_some()),
                signal: signal.clone(),
            };
            if !self.host.approve(&proposal) {
                return Err(GuardError::Cancelled);
            }
            signal.check()?;
            self.host.delay(85);
            signal.check()?;
            check(true)?;
            // 问的是这个程序，不能在另一个程序里执行
            if let Some(a) = &app {
                if self.host.front().map(|f| f.id) != Some(a.id.clone()) {
                    return Err(GuardError::TargetChanged);
                }
            }
            // 问题里引用了某个窗口里的原话，按键也必须发到那个窗口
            if !words.is_empty() && !self.in_window(&typed_window, item.as_ref()) {
                return Err(GuardError::TargetChanged);
            }
            signal.check()?;
        }
        // 确认之后，目标附近必须还和问的时候一样。没有可读控件的应用也靠这一步保护
        let now = self.host.read();
        signal.check()?;
        if !now.is_some_and(|n| self.host.patch_matches(&frame, &n, step)) {
            return Err(GuardError::TargetChanged);
        }
        check(false)?;
        let Some(item) = item else { return Ok(Before { frame: Some(frame), ..Default::default() }) };
        if center_button(step, &item) {
            let ok = self.host.press(&item.window, &item.control);
            check(false)?;
            signal.check()?;
            // 超时的按下可能其实成功了，绝不补发第二次点击
            if !ok {
                return Err(GuardError::PressUnconfirmed);
            }
            return Ok(Before { pressed: true, ..Default::default() });
        }
        Ok(Before { frame: Some(frame), target: Some((item.window, item.control)), pressed: false })
    }

    /// 鼠标移到位、真正按下之前，再核对一次控件和画面
    pub fn recheck(&mut self, before: &Before, step: &Step) -> Result<(), GuardError> {
        let signal = self.signal.clone();
        if let Some((window, control)) = &before.target {
            if !self.host.matches(window, control) {
                return Err(GuardError::TargetChanged);
            }
        }
        signal.check()?;
        let now = self.host.read();
        signal.check()?;
        match (&before.frame, now) {
            (Some(frame), Some(now)) if self.host.patch_matches(frame, &now, step) => Ok(()),
            _ => Err(GuardError::TargetChanged),
        }
    }

    /// 执行后看画面有没有变，返回给模型的反馈。`more` 表示这批后面还有动作
    pub fn after(&mut self, step: &Step, more: bool) -> Result<String, GuardError> {
        if !mutates(step) {
            return Ok(String::new());
        }
        // 别的输入可能已经把字发出去了，或者打开了另一段对话
        if !matches!(step.action.as_str(), "type" | "scroll") {
            self.typed = None;
        }
        let signal = self.signal.clone();
        let Some(base) = self.observation.as_ref().map(|o| o.frame.clone()) else { return Ok(String::new()) };
        let local = step.is_click() && step.x.is_some_and(f64::is_finite) && step.y.is_some_and(f64::is_finite);
        let next = |g: &Self| -> Result<Arc<Frame>, GuardError> {
            signal.check()?;
            let frame = g.host.read();
            signal.check()?;
            frame.ok_or(GuardError::NoScreen)
        };
        let drag = step.drags();
        let unchanged = |g: &Self, frame: &Frame| *frame == *base || (drag && g.host.path_unchanged(&base, frame, step)) || (local && g.host.patch_matches(&base, frame, step));
        let mut frame = next(self)?;
        let mut same = unchanged(self, &frame);
        if same {
            // 有的应用反应慢，再看一次（不发任何输入）
            self.host.delay(120);
            frame = next(self)?;
            same = unchanged(self, &frame);
        }
        self.unverified = same;
        self.unverified_click = same && local;
        self.retry = if same { self.attempt.clone() } else { None };
        self.cached = Some((frame.clone(), self.host.now_ms()));
        // 同一次回复里可能还有下一步：保留画面，但控件身份必须重读
        self.observation = Some(Observation { frame, map: None, observed: false });
        Ok(if same {
            format!("{}{}", if local { UNCERTAIN_CLICK } else { UNCERTAIN }, if more { SKIPPED } else { "" })
        } else {
            CHANGED.to_string()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;

    use super::*;

    /// 测试用的画面：同一个标签就是同一帧
    fn fr(label: &str) -> Arc<Frame> {
        Arc::new(Frame { width: label.len() as u32, height: 1, bgra: label.bytes().flat_map(|b| [b, b, b, 255]).collect() })
    }

    #[allow(non_snake_case)]
    fn OK(_: bool) -> Result<(), Pause> {
        Ok(())
    }

    fn button(name: &str) -> Control {
        Control { id: "local-only-id".into(), role: "button".into(), name: name.into(), x: 550.0, y: 380.0, width: 100.0, height: 40.0 }
    }

    struct Fake {
        bounds: Bounds,
        controls: RefCell<Option<Vec<Control>>>,
        window: RefCell<String>,
        screen: RefCell<VecDeque<&'static str>>,
        idle: &'static str,
        read_hook: RefCell<Option<Hook>>,
        allow: RefCell<Allow>,
        press_fn: RefCell<Ctl>,
        matches_fn: RefCell<Ctl>,
        patch: RefCell<Option<Patch>>,
        settles: Cell<bool>,
        front: RefCell<Option<App>>,
        mode: Cell<ReviewMode>,
        events: RefCell<Vec<String>>,
        asked: RefCell<Vec<Proposal>>,
    }

    impl Fake {
        /// 与 control-guard.test.js 的 setup 相同：1200×800，正中一个 Search 按钮，全部都问
        fn guard() -> Self {
            Fake {
                bounds: Bounds { x: 0.0, y: 0.0, width: 1200.0, height: 800.0 },
                controls: RefCell::new(Some(vec![button("Search")])),
                window: RefCell::new("private-window".into()),
                screen: RefCell::new(VecDeque::new()),
                idle: "before",
                read_hook: RefCell::new(None),
                allow: RefCell::new(allow_fn(|_, _| true)),
                press_fn: RefCell::new(ctl_fn(|_, _, _| true)),
                matches_fn: RefCell::new(ctl_fn(|_, _, _| true)),
                patch: RefCell::new(None),
                settles: Cell::new(false),
                front: RefCell::new(None),
                mode: Cell::new(ReviewMode::All),
                events: RefCell::new(Vec::new()),
                asked: RefCell::new(Vec::new()),
            }
        }
        /// 与 approval.test.js 的 setup 相同：100×100，正中一个按钮，只在有代价时问，画面永远"一样"
        fn approval(name: &str) -> Self {
            let f = Fake::guard();
            *f.controls.borrow_mut() = Some(vec![Control {
                id: "1".into(),
                role: "button".into(),
                name: name.into(),
                x: 40.0,
                y: 40.0,
                width: 20.0,
                height: 20.0,
            }]);
            *f.window.borrow_mut() = "w".into();
            *f.patch.borrow_mut() = Some(patch_fn(|_, _, _| true));
            *f.front.borrow_mut() = Some(browser());
            f.mode.set(ReviewMode::Matters);
            Fake { bounds: Bounds { x: 0.0, y: 0.0, width: 100.0, height: 100.0 }, idle: "frame", ..f }
        }
        fn screen(self, frames: &[&'static str]) -> Self {
            self.screen.borrow_mut().extend(frames);
            self
        }
        fn events(&self) -> Vec<String> {
            self.events.borrow().clone()
        }
    }

    type Allow = Box<dyn FnMut(&Fake, &Proposal) -> bool>;
    type Ctl = Box<dyn Fn(&Fake, &str, &Control) -> bool>;
    type Patch = Box<dyn FnMut(&Frame, &Frame, &Step) -> bool>;
    type Hook = Box<dyn FnMut() -> Option<Arc<Frame>>>;
    fn allow_fn(f: impl FnMut(&Fake, &Proposal) -> bool + 'static) -> Allow {
        Box::new(f)
    }
    fn ctl_fn(f: impl Fn(&Fake, &str, &Control) -> bool + 'static) -> Ctl {
        Box::new(f)
    }
    fn patch_fn(f: impl FnMut(&Frame, &Frame, &Step) -> bool + 'static) -> Patch {
        Box::new(f)
    }
    fn hook_fn(f: impl FnMut() -> Option<Arc<Frame>> + 'static) -> Hook {
        Box::new(f)
    }

    impl Host for Fake {
        fn bounds(&self) -> Option<Bounds> {
            Some(self.bounds)
        }
        fn snapshot(&self) -> Option<Snapshot> {
            let controls = self.controls.borrow().clone()?;
            Some(Snapshot { window: self.window.borrow().clone(), controls })
        }
        fn matches(&self, window: &str, control: &Control) -> bool {
            self.events.borrow_mut().push("matches".into());
            (&*self.matches_fn.borrow())(self, window, control)
        }
        fn press(&self, window: &str, control: &Control) -> bool {
            self.events.borrow_mut().push("press".into());
            (&*self.press_fn.borrow())(self, window, control)
        }
        fn read(&self) -> Option<Arc<Frame>> {
            if let Some(hook) = self.read_hook.borrow_mut().as_mut() {
                return hook();
            }
            Some(fr(self.screen.borrow_mut().pop_front().unwrap_or(self.idle)))
        }
        fn front(&self) -> Option<App> {
            self.front.borrow().clone()
        }
        fn approve(&self, proposal: &Proposal) -> bool {
            self.events.borrow_mut().push("ask".into());
            self.asked.borrow_mut().push(proposal.clone());
            (&mut *self.allow.borrow_mut())(self, proposal)
        }
        fn show_label(&self, label: &str, x: i64, y: i64) {
            self.events.borrow_mut().push(format!("label {label} {x},{y}"));
        }
        fn review_mode(&self) -> ReviewMode {
            self.mode.get()
        }
        fn delay(&self, _ms: u64) {}
        fn settles(&self) -> bool {
            self.settles.get()
        }
        fn patch_matches(&self, old: &Frame, current: &Frame, step: &Step) -> bool {
            match self.patch.borrow_mut().as_mut() {
                Some(f) => f(old, current, step),
                None => old == current,
            }
        }
    }

    fn browser() -> App {
        App { id: "chrome.exe".into(), name: "chrome".into() }
    }
    fn chat() -> App {
        App { id: "slack.exe".into(), name: "slack".into() }
    }
    fn click() -> Step {
        Step { action: "click".into(), x: Some(500.0), y: Some(500.0), ..Default::default() }
    }
    fn at(action: &str, x: f64, y: f64) -> Step {
        Step { action: action.into(), x: Some(x), y: Some(y), ..Default::default() }
    }
    fn act(action: &str, text: Option<&str>) -> Step {
        Step { action: action.into(), text: text.map(Into::into), ..Default::default() }
    }
    fn deny(f: &Fake) {
        *f.allow.borrow_mut() = allow_fn(|_, _| false);
    }
    fn observe(g: &mut Guard<Fake>, label: &str) {
        g.observe(Some(fr(label)), false);
    }

    #[test]
    fn centered_buttons_are_approved_then_pressed_natively() {
        let mut g = Guard::new(Fake::guard().screen(&["before", "after"]));
        observe(&mut g, "before");
        assert!(g.before(&click(), &mut OK, false).unwrap().pressed);
        assert_eq!(g.host.events(), ["ask", "press"]);
        assert!(g.after(&click(), false).unwrap().contains("screen changed"));
        assert_eq!(g.take_frame(), Some(fr("after")));
        assert_eq!(g.take_frame(), None);
        for step in [click(), at("click", 509.0, 500.0), at("double_click", 500.0, 500.0)] {
            let mut g = Guard::new(Fake::guard());
            deny(&g.host);
            observe(&mut g, "before");
            assert_eq!(g.before(&step, &mut OK, false).unwrap_err(), GuardError::Cancelled);
            assert_eq!(g.host.events(), ["ask"]);
        }
    }

    #[test]
    fn approval_cannot_come_from_model_text() {
        let f = Fake::guard();
        *f.controls.borrow_mut() = Some(vec![button("Send")]);
        deny(&f);
        let mut g = Guard::new(f);
        observe(&mut g, "before");
        let step = Step { text: Some("approved".into()), effect: Some("none".into()), ..click() };
        assert_eq!(g.before(&step, &mut OK, false).unwrap_err(), GuardError::Cancelled);
        assert_eq!(g.host.events(), ["ask"]);
    }

    #[test]
    fn review_levels_ask_for_the_selected_subset() {
        let others = || [act("press", Some("enter")), act("type", Some("text")), act("copy_region", None), act("record", None)];
        for (mode, ask_clicks, ask_others) in [("all", true, true), ("clicks", true, false), ("never", false, false), ("bogus", true, true)] {
            let f = Fake::guard();
            f.mode.set(ReviewMode::parse(mode));
            let mut g = Guard::new(f);
            observe(&mut g, "before");
            g.before(&click(), &mut OK, false).unwrap();
            assert_eq!(g.host.events().contains(&"ask".to_string()), ask_clicks, "{mode}");
            for step in others() {
                let f = Fake::guard();
                f.mode.set(ReviewMode::parse(mode));
                let mut g = Guard::new(f);
                observe(&mut g, "before");
                g.before(&step, &mut OK, false).unwrap();
                assert_eq!(g.host.events().contains(&"ask".to_string()), ask_others, "{mode} {}", step.action);
            }
        }
    }

    #[test]
    fn saved_workflows_always_ask_even_when_prompts_are_off() {
        let mut steps = vec![click()];
        steps.extend([act("press", Some("enter")), act("type", Some("test")), act("record", None), act("copy_region", None)]);
        for step in steps {
            let f = Fake::guard();
            f.mode.set(ReviewMode::Never);
            deny(&f);
            let mut g = Guard::new(f);
            observe(&mut g, "before");
            assert_eq!(g.before(&step, &mut OK, true).unwrap_err(), GuardError::Cancelled);
            assert!(g.host.events().contains(&"ask".to_string()));
            assert!(!g.host.events().contains(&"press".to_string()));
        }
    }

    #[test]
    fn opening_an_app_asks_only_when_every_step_must_be_seen() {
        for (strict, asked) in [(false, 0), (true, 1)] {
            let mut g = Guard::new(Fake::guard());
            observe(&mut g, "before");
            g.before(&act("open", Some("notepad")), &mut OK, strict).unwrap();
            assert_eq!(g.host.asked.borrow().len(), asked, "{strict}");
        }
    }

    #[test]
    fn a_new_call_from_the_same_agent_cannot_repeat_an_input_without_effect() {
        let mut g = Guard::new(Fake::guard());
        observe(&mut g, "before");
        let step = at("double_click", 500.0, 500.0);
        g.before(&step, &mut OK, true).unwrap();
        assert!(g.after(&step, false).unwrap().contains("No visible change"));
        g.signal().abort();
        g.adopt(Signal::default());
        observe(&mut g, "before");
        assert_eq!(g.before(&step, &mut OK, true).unwrap_err(), GuardError::NoEffect);
        assert!(!g.signal().aborted());
    }

    #[test]
    fn typing_after_another_step_compares_with_the_settled_screen() {
        // 上一步刚做完的画面是 drawing，画完是 drawn，之后没再变
        let run = |settles: bool, then: &'static str, step: Step| {
            let mut g = Guard::new(Fake::guard().screen(&["drawing"]));
            g.host.settles.set(settles);
            observe(&mut g, "before");
            g.after(&act("type", Some("a")), true).unwrap();
            g.host.screen.borrow_mut().extend(["drawn", then]);
            g.before(&step, &mut OK, true).map(|_| ())
        };
        let press = || act("press", Some("ctrl+a"));
        assert_eq!(run(true, "drawn", press()), Ok(()));
        assert_eq!(run(true, "another page", press()), Err(GuardError::TargetChanged), "问的时候和按的时候不一样照样停");
        assert_eq!(run(false, "drawn", press()), Err(GuardError::TargetChanged));
        assert_eq!(run(true, "drawn", at("double_click", 500.0, 500.0)), Err(GuardError::TargetChanged), "点击不换基准");
    }

    #[test]
    fn a_changed_target_or_failed_press_never_falls_back_to_the_pointer() {
        for case in ["changed", "press-false"] {
            let f = Fake::guard();
            *f.controls.borrow_mut() = Some(vec![button("Delete")]);
            if case == "changed" {
                f.screen.borrow_mut().push_back("changed");
            } else {
                *f.press_fn.borrow_mut() = ctl_fn(|_, _, _| false);
            }
            let mut g = Guard::new(f);
            observe(&mut g, "before");
            let err = g.before(&click(), &mut OK, false).unwrap_err();
            if case == "changed" {
                assert_eq!(err, GuardError::TargetChanged);
                assert_eq!(g.host.events(), ["ask"]);
            } else {
                assert_eq!(err, GuardError::PressUnconfirmed);
                assert_eq!(g.host.events(), ["ask", "press"]);
            }
        }
    }

    #[test]
    fn the_raw_click_patch_is_rechecked_when_the_app_has_no_controls() {
        let f = Fake::guard().screen(&["before", "moved"]);
        *f.controls.borrow_mut() = None;
        let mut g = Guard::new(f);
        observe(&mut g, "before");
        let result = g.before(&click(), &mut OK, false).unwrap();
        assert!(!result.pressed && result.target.is_none());
        assert_eq!(g.recheck(&result, &click()).unwrap_err(), GuardError::TargetChanged);
        assert_eq!(g.host.events(), ["ask"]);
    }

    #[test]
    fn no_progress_stops_the_batch_and_blocks_a_shifted_repeat() {
        let mut g = Guard::new(Fake::guard());
        observe(&mut g, "before");
        g.before(&click(), &mut OK, false).unwrap();
        assert!(g.after(&click(), true).unwrap().ends_with(SKIPPED));
        assert!(g.unverified);
        assert_eq!(g.before(&act("press", Some("enter")), &mut OK, false).unwrap_err(), GuardError::WaitingForScreen);
        observe(&mut g, "before");
        assert_eq!(g.before(&at("click", 501.0, 500.0), &mut OK, false).unwrap_err(), GuardError::NoEffect);
        assert_eq!(g.host.events(), ["ask", "press"]);
        g.reset(false);
        assert!(!g.unverified);
    }

    #[test]
    fn an_unverified_coordinate_click_cannot_cross_a_rounding_boundary() {
        let f = Fake::guard();
        *f.controls.borrow_mut() = Some(vec![]);
        let mut g = Guard::new(f);
        let first = at("click", 502.0, 502.0);
        observe(&mut g, "before");
        g.before(&first, &mut OK, false).unwrap();
        g.after(&first, false).unwrap();
        observe(&mut g, "before");
        for (x, y) in [(503.0, 502.0), (502.0, 503.0), (498.0, 498.0)] {
            assert_eq!(g.before(&at("click", x, y), &mut OK, false).unwrap_err(), GuardError::NoEffect);
        }
        assert_eq!(g.host.events(), ["ask"]);
        g.before(&at("click", 507.0, 502.0), &mut OK, false).unwrap();
        assert_eq!(g.host.events(), ["ask", "ask"]);
    }

    #[test]
    fn retry_protection_respects_the_gesture_and_ends_with_the_request() {
        let f = Fake::guard();
        *f.controls.borrow_mut() = Some(vec![]);
        let mut g = Guard::new(f);
        observe(&mut g, "before");
        g.before(&click(), &mut OK, false).unwrap();
        g.after(&click(), false).unwrap();
        observe(&mut g, "before");
        g.before(&at("right_click", 500.0, 500.0), &mut OK, false).unwrap();
        g.reset(false);
        observe(&mut g, "before");
        g.before(&click(), &mut OK, false).unwrap();
        assert_eq!(g.host.events(), ["ask", "ask", "ask"]);
    }

    #[test]
    fn a_positionless_click_cannot_repeat_on_an_unchanged_screen() {
        let f = Fake::guard();
        *f.controls.borrow_mut() = Some(vec![]);
        let mut g = Guard::new(f);
        let bare = act("click", None);
        observe(&mut g, "before");
        g.before(&bare, &mut OK, false).unwrap();
        g.after(&bare, false).unwrap();
        observe(&mut g, "before");
        assert_eq!(g.before(&bare, &mut OK, false).unwrap_err(), GuardError::NoEffect);
        assert_eq!(g.host.events(), ["ask"]);
        g.before(&act("right_click", None), &mut OK, false).unwrap();
        assert_eq!(g.host.events(), ["ask", "ask"]);
    }

    #[test]
    fn aborted_or_empty_reads_never_become_the_observation() {
        let mut g = Guard::new(Fake::guard());
        let signal = g.signal();
        *g.host.read_hook.borrow_mut() = Some(hook_fn(move || {
            signal.abort();
            Some(fr("stale"))
        }));
        assert_eq!(g.before(&act("type", Some("hi")), &mut OK, false).unwrap_err(), GuardError::Aborted);
        assert!(g.observation.is_none());

        let mut empty = Guard::new(Fake::guard());
        *empty.host.read_hook.borrow_mut() = Some(hook_fn(|| None));
        assert_eq!(empty.before(&act("type", Some("hi")), &mut OK, false).unwrap_err(), GuardError::TargetChanged);
        assert!(empty.observation.is_none());
    }

    #[test]
    fn a_late_screen_update_is_sampled_once_without_more_input() {
        let mut g = Guard::new(Fake::guard().screen(&["before", "before", "after", "after", "next"]));
        observe(&mut g, "before");
        g.before(&click(), &mut OK, false).unwrap();
        assert!(g.after(&click(), false).unwrap().contains("screen changed"));
        g.before(&click(), &mut OK, false).unwrap();
        assert!(g.after(&click(), false).unwrap().contains("screen changed"));
        assert_eq!(g.host.events(), ["ask", "press", "ask", "press"]);
    }

    #[test]
    fn unrelated_motion_cannot_confirm_a_click() {
        let mut g = Guard::new(Fake::guard().screen(&["before", "clock1", "clock2"]));
        observe(&mut g, "before");
        g.before(&click(), &mut OK, false).unwrap();
        let samples = std::rc::Rc::new(RefCell::new(Vec::new()));
        let seen = samples.clone();
        *g.host.patch.borrow_mut() = Some(patch_fn(move |baseline, current, step| {
            assert_eq!(*baseline, *fr("before"));
            assert_eq!(*step, click());
            seen.borrow_mut().push(current.clone());
            true
        }));
        let message = g.after(&click(), true).unwrap();
        assert!(message.contains("near the click") && message.ends_with(SKIPPED));
        assert_eq!(*samples.borrow(), [(*fr("clock1")).clone(), (*fr("clock2")).clone()]);
        assert_eq!(g.take_frame(), Some(fr("clock2")));
        assert!(g.unverified_click);
        assert_eq!(g.before(&act("press", Some("enter")), &mut OK, false).unwrap_err(), GuardError::WaitingForScreen);
        g.reset(false);
        assert!(!g.unverified_click);
    }

    #[test]
    fn delayed_local_feedback_counts_and_other_actions_compare_whole_frames() {
        let mut g = Guard::new(Fake::guard().screen(&["clock", "local", "scrolled"]));
        *g.host.patch.borrow_mut() = Some(patch_fn(|_, current, _| *current == *fr("clock")));
        observe(&mut g, "before");
        assert!(g.after(&click(), false).unwrap().contains("screen changed"));
        assert_eq!(g.take_frame(), Some(fr("local")));
        assert!(!g.unverified);
        let scroll = Step { action: "scroll".into(), dy: Some(3.0), ..Default::default() };
        assert!(g.after(&scroll, false).unwrap().contains("screen changed"));
        assert_eq!(g.take_frame(), Some(fr("scrolled")));
    }

    #[test]
    fn cancellation_discards_pending_approval_and_verification() {
        let f = Fake::guard();
        *f.controls.borrow_mut() = Some(vec![button("Pay")]);
        *f.allow.borrow_mut() = allow_fn(|_, p| {
            p.signal.abort();
            true
        });
        let mut g = Guard::new(f);
        observe(&mut g, "before");
        assert_eq!(g.before(&click(), &mut OK, false).unwrap_err(), GuardError::Aborted);
        assert_eq!(g.host.events(), ["ask"]);
        g.reset(false);
        observe(&mut g, "before");
        let signal = g.signal();
        *g.host.read_hook.borrow_mut() = Some(hook_fn(move || {
            signal.abort();
            Some(fr("after"))
        }));
        assert_eq!(g.after(&click(), false).unwrap_err(), GuardError::Aborted);
        assert_eq!(g.take_frame(), None);
    }

    #[test]
    fn a_takeover_during_review_pauses_before_any_input() {
        let mut g = Guard::new(Fake::guard());
        observe(&mut g, "before");
        let mut check = |after_review: bool| if after_review { Err(Pause::TookControl) } else { Ok(()) };
        assert_eq!(g.before(&click(), &mut check, false).unwrap_err(), GuardError::Takeover(Pause::TookControl));
        assert_eq!(g.host.events(), ["ask"]);
    }

    #[test]
    fn local_pointing_checks_identity_and_never_presses() {
        let mut g = Guard::new(Fake::guard());
        assert!(g.point("Point to the search button.", "auto"));
        assert_eq!(g.host.events(), ["matches", "label search button 500,500"]);
        for case in 0..3 {
            let f = Fake::guard();
            match case {
                0 => *f.controls.borrow_mut() = Some(vec![button("Search"), button("Search")]),
                1 => *f.matches_fn.borrow_mut() = ctl_fn(|_, _, _| false),
                _ => *f.controls.borrow_mut() = None,
            }
            let mut g = Guard::new(f);
            assert!(!g.point("Highlight search", "auto"));
            assert!(!g.host.events().contains(&"press".to_string()));
        }
        for (language, input, name, label) in
            [("auto", "指出静音按钮", "静音", "静音按钮"), ("zh", "請指出靜音按鈕。", "靜音", "靜音按鈕"), ("zh-Hant", "请指出 Search 按钮！", "Search", "Search按钮")]
        {
            let f = Fake::guard();
            *f.controls.borrow_mut() = Some(vec![button(name)]);
            let mut g = Guard::new(f);
            assert!(g.point(input, language), "{input}");
            assert_eq!(g.host.events(), ["matches".to_string(), format!("label {label} 500,500")]);
        }
    }

    // ---------- 以下移植自 approval.test.js ----------

    fn middle() -> Step {
        click()
    }

    #[test]
    fn the_guard_asks_only_for_what_could_cost_something() {
        for (name, count) in [("Search", 0), ("Send", 1)] {
            let mut g = Guard::new(Fake::approval(name));
            observe(&mut g, "frame");
            g.before(&middle(), &mut OK, false).unwrap();
            assert_eq!(g.host.asked.borrow().len(), count, "{name}");
        }
        let f = Fake::approval("Delete");
        deny(&f);
        let mut g = Guard::new(f);
        observe(&mut g, "frame");
        let step = Step { effect: Some("none".into()), ..middle() };
        assert_eq!(g.before(&step, &mut OK, false).unwrap_err(), GuardError::Cancelled);
        let asked = g.host.asked.borrow();
        assert_eq!(asked[0].kind, Some("delete"));
        assert!(asked[0].hand);
    }

    #[test]
    fn a_saved_workflow_still_asks() {
        let mut g = Guard::new(Fake::approval("Search"));
        observe(&mut g, "frame");
        g.before(&middle(), &mut OK, true).unwrap();
        assert_eq!(g.host.asked.borrow().len(), 1);
    }

    #[test]
    fn an_answer_about_one_app_is_not_used_in_another() {
        let f = Fake::approval("Send");
        *f.front.borrow_mut() = Some(chat());
        *f.allow.borrow_mut() = allow_fn(|f, _| {
            *f.front.borrow_mut() = Some(browser());
            true
        });
        let mut g = Guard::new(f);
        observe(&mut g, "frame");
        assert_eq!(g.before(&middle(), &mut OK, false).unwrap_err(), GuardError::TargetChanged);
    }

    fn words(g: &Guard<Fake>) -> String {
        g.host.asked.borrow().last().map(|p| p.words.clone()).unwrap_or_else(|| "（没问）".into())
    }

    #[test]
    fn the_words_shown_for_send_are_the_ones_typed_in_that_app() {
        let f = Fake::approval("Send");
        *f.front.borrow_mut() = Some(chat());
        let mut g = Guard::new(f);
        g.wrote("See you at 6");
        observe(&mut g, "frame");
        g.before(&middle(), &mut OK, false).unwrap();
        assert_eq!(words(&g), "See you at 6");
        *g.host.front.borrow_mut() = Some(browser());
        g.reset(false);
        observe(&mut g, "frame");
        g.before(&middle(), &mut OK, false).unwrap();
        assert_eq!(words(&g), "");
    }

    #[test]
    fn old_words_never_appear_in_a_question_about_something_else() {
        let send = |change: &dyn Fn(&mut Guard<Fake>)| {
            let f = Fake::approval("Send");
            *f.front.borrow_mut() = Some(chat());
            *f.window.borrow_mut() = "one".into();
            let mut g = Guard::new(f);
            observe(&mut g, "frame");
            g.wrote("See you at 6");
            change(&mut g);
            observe(&mut g, "frame");
            g.before(&middle(), &mut OK, false).unwrap();
            words(&g)
        };
        assert_eq!(send(&|_| {}), "See you at 6");
        // 同一个程序、同一个窗口里的新请求
        assert_eq!(send(&|g| g.reset(false)), "");
        // 同一个程序的另一个窗口，或认不出的窗口
        assert_eq!(send(&|g| *g.host.window.borrow_mut() = "two".into()), "");
        assert_eq!(send(&|g| *g.host.window.borrow_mut() = String::new()), "");
        // 同一个窗口里点开了另一段对话
        assert_eq!(
            send(&|g| {
                g.after(&at("click", 9.0, 9.0), false).unwrap();
            }),
            ""
        );
    }

    #[test]
    fn sending_with_a_key_shows_words_only_from_the_same_window() {
        for (window, expected) in [("one", "See you at 6"), ("two", "")] {
            let f = Fake::approval("Send");
            *f.front.borrow_mut() = Some(chat());
            *f.controls.borrow_mut() = Some(vec![]);
            *f.window.borrow_mut() = "one".into();
            let mut g = Guard::new(f);
            g.wrote("See you at 6");
            *g.host.window.borrow_mut() = window.into();
            observe(&mut g, "frame");
            g.before(&act("press", Some("enter")), &mut OK, true).unwrap();
            assert_eq!(words(&g), expected);
        }
    }

    #[test]
    fn a_window_opened_after_the_last_look_never_gets_the_words_or_the_key() {
        let run = |step: &Step, look: Option<&str>, allowed: Option<&'static str>| {
            let f = Fake::approval("Send");
            *f.front.borrow_mut() = Some(chat());
            *f.window.borrow_mut() = "one".into();
            *f.matches_fn.borrow_mut() = ctl_fn(|f, window, _| *f.window.borrow() == window);
            *f.press_fn.borrow_mut() = ctl_fn(|f, window, _| *f.window.borrow() == window);
            *f.allow.borrow_mut() = allow_fn(move |f, _| {
                if let Some(w) = allowed {
                    *f.window.borrow_mut() = w.into();
                }
                true
            });
            let mut g = Guard::new(f);
            observe(&mut g, "frame");
            g.wrote("See you at 6");
            observe(&mut g, "frame");
            g.prepare();
            if let Some(w) = look {
                *g.host.window.borrow_mut() = w.into();
            }
            let result = g.before(step, &mut OK, true);
            (result, words(&g))
        };
        let enter = act("press", Some("enter"));
        for step in [enter.clone(), middle()] {
            let (result, said) = run(&step, None, None);
            assert!(result.is_ok());
            assert_eq!(said, "See you at 6");
            for look in ["two", ""] {
                let (_, said) = run(&step, Some(look), None);
                assert_eq!(said, "", "{} {look}", step.action);
            }
        }
        // 问题开着的时候，另一个窗口跑到了前面
        for allowed in ["two", ""] {
            let (result, _) = run(&enter, None, Some(allowed));
            assert_eq!(result.unwrap_err(), GuardError::TargetChanged);
        }
    }

    #[test]
    fn words_typed_in_two_steps_are_never_quoted_as_the_whole_message() {
        let between = [None, Some(Step { action: "scroll".into(), dy: Some(1.0), ..Default::default() }), Some(at("click", 9.0, 500.0))];
        for step in [act("press", Some("enter")), middle()] {
            for b in &between {
                let f = Fake::approval("Send");
                *f.front.borrow_mut() = Some(chat());
                let mut g = Guard::new(f);
                observe(&mut g, "frame");
                g.wrote("Don’t ");
                if let Some(b) = b {
                    g.after(b, false).unwrap();
                }
                observe(&mut g, "frame");
                g.wrote("send the money");
                observe(&mut g, "frame");
                g.before(&step, &mut OK, true).unwrap();
                assert_eq!(words(&g), "");
                // 下一个请求重新开始
                g.reset(false);
                observe(&mut g, "frame");
                g.wrote("Hello");
                g.before(&step, &mut OK, true).unwrap();
                assert_eq!(words(&g), "Hello");
            }
        }
    }
}
