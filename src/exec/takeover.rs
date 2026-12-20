//! 人一碰键盘鼠标，自动化就让路：检测正在打字、等确认快捷键松开、鼠标漂移、点击前对准、逐字输入。
//! 全部是纯逻辑，按键状态、时钟、等待都从外面传进来，方便测试。
//! 移植自 Opensky 的 app/input-guard.js（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。

use thiserror::Error;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum Pause {
    #[error("已暂停：你接管了操作")]
    TookControl,
    #[error("已暂停：目标变了，请重新发起")]
    TargetChanged,
    #[error("已暂停：鼠标偏离了目标")]
    PointerMoved,
    #[error("已停止")]
    Stopped,
    #[error("已暂停：你又说了话")]
    Spoke,
    #[error("{0}")]
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

pub const fn point(x: f64, y: f64) -> Point {
    Point { x, y }
}

fn distance(a: Point, b: Point) -> f64 {
    (a.x - b.x).hypot(a.y - b.y)
}

// ---------------- 鼠标漂移 ----------------

/// 灵敏 / 标准 / 手柄 三档容差（逻辑像素）
fn limit(mode: &str) -> f64 {
    match mode {
        "sensitive" => 5.0,
        "controller" => 16.0,
        _ => 10.0,
    }
}

/// 不认识的设置一律退回默认档：Windows 上是标准
pub fn pointer_mode(value: Option<&str>) -> &'static str {
    match value {
        Some("sensitive") => "sensitive",
        Some("controller") => "controller",
        Some("standard") => "standard",
        _ => "standard",
    }
}

/// 执行过程中总是从预期位置量起，被接受的偏移不会让下一步越漂越远
pub fn moved_during_action(mode: Option<&str>, expected: Point, current: Point) -> bool {
    distance(expected, current) > limit(pointer_mode(mode))
}

/// 等模型回复时观察鼠标：超过容差就当作人接管了。只有手柄档会跟随缓慢漂移，并且有单次和总量上限。
pub struct MovementWatch {
    mode: &'static str,
    limit: f64,
    origin: Option<Point>,
    anchor: Point,
    previous: f64,
}

impl MovementWatch {
    pub fn new(mode: Option<&str>) -> Self {
        let mode = pointer_mode(mode);
        Self { mode, limit: limit(mode).max(6.0), origin: None, anchor: point(0.0, 0.0), previous: 0.0 }
    }

    /// 喂一个采样点，返回 true 表示人动了鼠标
    pub fn moved(&mut self, p: Point, now_ms: f64) -> bool {
        let Some(origin) = self.origin else {
            self.origin = Some(p);
            self.anchor = p;
            self.previous = now_ms;
            return false;
        };
        let offset = distance(self.anchor, p);
        if offset > self.limit {
            return true;
        }
        if self.mode == "controller" {
            if distance(origin, p) > 64.0 {
                return true;
            }
            // 摇杆缓慢漂移最多每秒 25 逻辑像素
            let allowance = (now_ms - self.previous).clamp(0.0, 150.0) / 40.0;
            self.previous = now_ms;
            let fraction = if offset > 0.0 { (allowance / offset).min(1.0) } else { 0.0 };
            self.anchor = point(self.anchor.x + (p.x - self.anchor.x) * fraction, self.anchor.y + (p.y - self.anchor.y) * fraction);
        }
        false
    }
}

/// Windows 的点击总是发在光标当前位置。容差只用来决定要不要再对准一次，绝不接受"差不多"的位置。
pub trait Screen {
    fn dip_to_screen(&self, p: Point) -> Point;
    fn cursor(&self) -> Point;
}

pub fn align_pointer(target: Point, current: Point, screen: &dyn Screen, mv: &mut dyn FnMut(Point), mode: Option<&str>) -> Result<(), Pause> {
    let at = |p: Point| p.x == target.x && p.y == target.y;
    if at(current) {
        return Ok(());
    }
    let physical = screen.dip_to_screen(target);
    mv(physical);
    let observed = screen.cursor();
    if at(observed) {
        return Ok(());
    }
    if mode.is_some() && !moved_during_action(mode, target, observed) {
        mv(physical);
        if at(screen.cursor()) {
            return Ok(());
        }
    }
    Err(Pause::PointerMoved)
}

// ---------------- 键盘 ----------------

/// 正在按着的虚拟键（跳过手柄状态码 0xC3–0xDA，它们不是打字）
pub fn held_keys(held: &dyn Fn(i32) -> i16) -> Vec<i32> {
    (8..223).filter(|vk| !(0xc3..=0xda).contains(vk)).filter(|&vk| held(vk) < 0).collect()
}

/// 有任何键按着就算人在打字
pub fn typing(held: &dyn Fn(i32) -> i16) -> bool {
    (8..223).filter(|vk| !(0xc3..=0xda).contains(vk)).any(|vk| held(vk) < 0)
}

/// 等待期间的外部环境
pub struct Wait<'a> {
    pub held: &'a dyn Fn(i32) -> i16,
    /// 用户点了停止
    pub stopped: &'a dyn Fn() -> bool,
    /// 焦点等发生了变化
    pub interrupted: &'a dyn Fn() -> bool,
    pub now: &'a dyn Fn() -> f64,
    pub delay: &'a mut dyn FnMut(u64),
}

/// Windows 在按下时触发。只有第一次采样时就按着的键可以继续按着，松开一个就少一个例外。
/// 出现别的键、鼠标键、焦点变化，或者 600 毫秒还没松开，都当作人接管了。
fn wait_for_release(allowed: &[i32], w: &mut Wait) -> Result<(), Pause> {
    let mut remaining: Vec<i32> = allowed.to_vec();
    let deadline = (w.now)() + 600.0;
    loop {
        if (w.stopped)() {
            return Err(Pause::Stopped);
        }
        let down = held_keys(w.held);
        if (w.now)() >= deadline
            || (w.interrupted)()
            || [1, 2, 4, 5, 6].iter().any(|&b| (w.held)(b) < 0)
            || down.iter().any(|k| !remaining.contains(k))
        {
            return Err(Pause::TookControl);
        }
        if down.is_empty() {
            return Ok(());
        }
        remaining = down;
        (w.delay)(12);
    }
}

/// 按 Ctrl+Shift+Enter 确认后，等这几个键全部松开再动手（含左右修饰键）
pub fn wait_for_approval_release(w: &mut Wait) -> Result<(), Pause> {
    wait_for_release(&[13, 16, 17, 0xa0, 0xa1, 0xa2, 0xa3], w)
}

/// 用回车提交命令后，等回车单独松开
pub fn wait_for_enter_release(w: &mut Wait) -> Result<(), Pause> {
    wait_for_release(&[13], w)
}

/// 逐字输入的驱动
pub trait TypeDriver {
    /// 当前前台窗口
    fn active(&self) -> isize;
    fn type_text(&mut self, character: &str) -> Result<(), Pause>;
}

/// 每次只发一个码点（emoji 这种代理对也算一个），每个之前都重新检查人有没有接管、前台窗口有没有换；
/// 记事本处理太快的 VK_PACKET 会重复字符，所以每个字之间等 15 毫秒。目标窗口必须在等待确认之前就选定。
pub fn type_text(
    text: &str,
    driver: &mut dyn TypeDriver,
    check: &mut dyn FnMut() -> Result<(), Pause>,
    delay: &mut dyn FnMut(u64),
    target: Option<isize>,
) -> Result<(), Pause> {
    let mut buf = [0u8; 4];
    for c in text.chars() {
        check()?;
        match target {
            Some(t) if driver.active() == t => {}
            _ => return Err(Pause::TargetChanged),
        }
        driver.type_text(c.encode_utf8(&mut buf))?;
        delay(15);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn gamepad_state_cannot_masquerade_as_typing_or_mask_real_keys() {
        let held = RefCell::new((0xc3..=0xda).collect::<Vec<i32>>());
        let state = |vk: i32| if held.borrow().contains(&vk) { -32768i16 } else { 0 };
        assert!(!typing(&state));
        for key in [8, 13, 16, 27, 65, 0xc0, 0xdb, 0xde] {
            held.borrow_mut().push(key);
            assert!(typing(&state), "{key}");
            held.borrow_mut().pop();
        }
        assert!(!typing(&|_| 1));
    }

    struct Fake {
        events: Vec<String>,
        window: isize,
    }
    impl TypeDriver for Fake {
        fn active(&self) -> isize {
            self.window
        }
        fn type_text(&mut self, c: &str) -> Result<(), Pause> {
            self.events.push(c.to_string());
            Ok(())
        }
    }

    #[test]
    fn types_one_code_point_per_turn_with_a_fresh_check() {
        let text = "hello 123\n你好🌐!";
        let log = RefCell::new(Vec::<String>::new());
        let mut d = Fake { events: Vec::new(), window: 1 };
        type_text(text, &mut d, &mut || { log.borrow_mut().push("check".into()); Ok(()) }, &mut |ms| log.borrow_mut().push(ms.to_string()), Some(1)).unwrap();
        assert_eq!(d.events, text.chars().map(String::from).collect::<Vec<_>>());
        assert_eq!(log.borrow().len(), text.chars().count() * 2);
    }

    #[test]
    fn never_sends_the_rest_of_a_string_to_another_window() {
        let mut d = Fake { events: Vec::new(), window: 2 };
        assert_eq!(type_text("abc", &mut d, &mut || Ok(()), &mut |_| {}, Some(1)), Err(Pause::TargetChanged));
        assert_eq!(type_text("abc", &mut d, &mut || Ok(()), &mut |_| {}, None), Err(Pause::TargetChanged));
        assert!(d.events.is_empty());
        let mut n = 0;
        let mut d = Fake { events: Vec::new(), window: 1 };
        let r = type_text("abc", &mut d, &mut || { n += 1; if n == 2 { Err(Pause::TookControl) } else { Ok(()) } }, &mut |_| {}, Some(1));
        assert_eq!(r, Err(Pause::TookControl));
        assert_eq!(d.events, ["a"]);
    }

    /// 按采样序列回放按键状态：每次 delay 前进到下一个采样
    fn run_samples(f: fn(&mut Wait) -> Result<(), Pause>, samples: &[&[i32]], interrupt_at: Option<usize>, stop_at: Option<usize>) -> (Result<(), Pause>, f64) {
        let index = Cell::new(0usize);
        let elapsed = Cell::new(0f64);
        let held = |k: i32| if samples[index.get().min(samples.len() - 1)].contains(&k) { -32768i16 } else { 0 };
        let stopped = || stop_at.is_some_and(|s| index.get() >= s);
        let interrupted = || interrupt_at == Some(index.get());
        let now = || elapsed.get();
        let mut delay = |ms: u64| {
            elapsed.set(elapsed.get() + ms as f64);
            index.set(index.get() + 1);
        };
        let r = f(&mut Wait { held: &held, stopped: &stopped, interrupted: &interrupted, now: &now, delay: &mut delay });
        (r, elapsed.get())
    }

    #[test]
    fn waits_for_the_approval_keys_to_lift() {
        let chord: &[i32] = &[13, 16, 17, 0xa0, 0xa3];
        let mut samples = vec![chord; 12];
        samples.push(&[17, 0xa3]);
        samples.push(&[]);
        let (r, elapsed) = run_samples(wait_for_approval_release, &samples, None, None);
        assert_eq!(r, Ok(()));
        assert!(elapsed > 85.0);
        let (r, elapsed) = run_samples(wait_for_approval_release, &[&[]], None, None);
        assert_eq!((r, elapsed), (Ok(()), 0.0));
    }

    #[test]
    fn rejects_other_input_a_fresh_modifier_or_a_repressed_enter() {
        for key in [1, 2, 4, 5, 6, 13, 18, 27, 65, 0xa1, 0xa3] {
            let third = [16, 17, key];
            let (r, _) = run_samples(wait_for_approval_release, &[&[13, 16, 17], &[16, 17], &third, &[]], None, None);
            assert_eq!(r, Err(Pause::TookControl), "{key}");
        }
        let (r, _) = run_samples(wait_for_approval_release, &[&[16], &[16], &[]], Some(1), None);
        assert_eq!(r, Err(Pause::TookControl));
    }

    #[test]
    fn fails_closed_on_a_stuck_shortcut_or_stop() {
        let (r, elapsed) = run_samples(wait_for_approval_release, &[&[13, 16, 17]], None, None);
        assert_eq!(r, Err(Pause::TookControl));
        assert_eq!(elapsed, 600.0);
        let (r, _) = run_samples(wait_for_approval_release, &[&[13], &[]], None, Some(1));
        assert_eq!(r, Err(Pause::Stopped));
    }

    #[test]
    fn typed_commands_wait_for_enter_alone() {
        let (r, elapsed) = run_samples(wait_for_enter_release, &[&[13], &[13], &[13], &[]], None, None);
        assert_eq!(r, Ok(()));
        assert!(elapsed > 0.0);
        for key in [1, 2, 4, 5, 6, 16, 17, 18, 27, 65] {
            let second = [13, key];
            let (r, _) = run_samples(wait_for_enter_release, &[&[13], &second, &[]], None, None);
            assert_eq!(r, Err(Pause::TookControl), "{key}");
        }
        let (r, _) = run_samples(wait_for_enter_release, &[&[13], &[13], &[]], Some(2), None);
        assert_eq!(r, Err(Pause::TookControl));
        let (r, elapsed) = run_samples(wait_for_enter_release, &[&[13]], None, None);
        assert_eq!((r, elapsed), (Err(Pause::TookControl), 600.0));
    }

    #[test]
    fn pointer_modes_have_bounded_defaults() {
        for mode in [None, Some(""), Some("off"), Some("constructor"), Some("999")] {
            assert_eq!(pointer_mode(mode), "standard");
        }
        assert_eq!(pointer_mode(Some("controller")), "controller");
    }

    #[test]
    fn action_drift_is_relative_to_the_target() {
        for (mode, limit) in [("sensitive", 5.0), ("standard", 10.0), ("controller", 16.0)] {
            let target = point(-20.0, 80.0);
            let mut x = 0.0;
            while x <= limit {
                assert!(!moved_during_action(Some(mode), target, point(x - 20.0, 80.0)));
                x += 1.0;
            }
            assert!(moved_during_action(Some(mode), target, point(limit - 20.0, 81.0)));
            assert!(moved_during_action(Some(mode), target, point(-20.0, 79.0 - limit)));
        }
    }

    #[test]
    fn standard_tolerates_small_drift_and_sensitive_keeps_six() {
        for (mode, limit) in [("standard", 10), ("sensitive", 6)] {
            let mut w = MovementWatch::new(Some(mode));
            for i in 0..=limit {
                assert!(!w.moved(point(i as f64, 0.0), 45.0 * i as f64));
            }
            assert!(w.moved(point((limit + 1) as f64, 0.0), 45.0 * (limit + 1) as f64));
            assert!(!MovementWatch::new(Some(mode)).moved(point(300.0, 0.0), 0.0));
        }
    }

    #[test]
    fn controller_follows_slow_drift_but_stops_at_the_outer_limit() {
        let mut w = MovementWatch::new(Some("controller"));
        for i in 0..=64 {
            assert!(!w.moved(point(i as f64, 0.0), 45.0 * i as f64), "{i}");
        }
        assert!(w.moved(point(65.0, 0.0), 45.0 * 65.0));

        let mut jump = MovementWatch::new(Some("controller"));
        jump.moved(point(0.0, 0.0), 0.0);
        assert!(jump.moved(point(17.0, 0.0), 10000.0));

        let mut sustained = MovementWatch::new(Some("controller"));
        sustained.moved(point(0.0, 0.0), 0.0);
        assert!(!sustained.moved(point(8.0, 0.0), 45.0));
        assert!(!sustained.moved(point(16.0, 0.0), 90.0));
        assert!(sustained.moved(point(24.0, 0.0), 135.0));

        let mut stalled = MovementWatch::new(Some("controller"));
        stalled.moved(point(0.0, 0.0), 0.0);
        assert!(!stalled.moved(point(16.0, 0.0), 10000.0));
        assert!(stalled.moved(point(20.0, 0.0), 10045.0));
    }

    struct FakeScreen {
        cursor: RefCell<Vec<Point>>,
    }
    impl Screen for FakeScreen {
        fn dip_to_screen(&self, p: Point) -> Point {
            point(p.x * 2.0, p.y * 2.0)
        }
        fn cursor(&self) -> Point {
            let mut c = self.cursor.borrow_mut();
            if c.len() > 1 { c.remove(0) } else { c[0] }
        }
    }

    #[test]
    fn realigns_tolerated_drift_and_fails_closed_on_a_miss() {
        let target = point(-500.0, 300.0);
        let moves = RefCell::new(Vec::new());
        // 第一次没对准（漂了 3 像素，在容差内），重试一次后对准
        let s = FakeScreen { cursor: RefCell::new(vec![point(-497.0, 300.0), target]) };
        assert_eq!(align_pointer(target, point(0.0, 0.0), &s, &mut |p| moves.borrow_mut().push(p), Some("standard")), Ok(()));
        assert_eq!(*moves.borrow(), [point(-1000.0, 600.0), point(-1000.0, 600.0)]);
        // 漂太远不重试
        let s = FakeScreen { cursor: RefCell::new(vec![point(-450.0, 300.0)]) };
        assert_eq!(align_pointer(target, point(0.0, 0.0), &s, &mut |_| {}, Some("standard")), Err(Pause::PointerMoved));
        // 重试后仍差一点也不接受
        let s = FakeScreen { cursor: RefCell::new(vec![point(-497.0, 300.0), point(-499.0, 300.0)]) };
        assert_eq!(align_pointer(target, point(0.0, 0.0), &s, &mut |_| {}, Some("standard")), Err(Pause::PointerMoved));
        // 已经在目标上就什么都不做
        assert_eq!(align_pointer(target, target, &s, &mut |_| panic!("不该移动"), None), Ok(()));
    }
}
