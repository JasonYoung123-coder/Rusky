//! 人在任务执行中开口说话：先停手等他说完，再照新说的话接着做。
//!
//! - 按着说话热键、正在听、正在识别时，桌面动作一律等着（热键往往是 Ctrl，按着它打字会变成快捷键）
//! - 识别结果由 megaMaster 判断："停止"是取消，"允许"是回答问题，其余的经 `desktop.say` 送到这里
//! - 有没看过的话时，还没做的步骤作废，让模型照新的话重新给

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// 识别结束后再等这么久：megaMaster 要判断这句话是什么，再把它送回来
const GRACE: Duration = Duration::from_millis(400);

static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static ENDED: Mutex<Option<Instant>> = Mutex::new(None);
static OPEN: AtomicBool = AtomicBool::new(false);
static SAID: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 一次录音和识别。离开作用域就算说完了
pub struct Speaking;

pub fn speaking() -> Speaking {
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    Speaking
}

impl Drop for Speaking {
    fn drop(&mut self) {
        *ENDED.lock().unwrap() = Some(Instant::now());
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 没有人在说话，而且刚才那句话已经有了着落
pub fn quiet() -> bool {
    !crate::hotkey::held() && ACTIVE.load(Ordering::SeqCst) == 0 && ENDED.lock().unwrap().is_none_or(|t| t.elapsed() >= GRACE)
}

/// 刚才那句话已经有着落（开始了任务、交给了任务或回答了问题），不用再等
pub fn placed() {
    *ENDED.lock().unwrap() = None;
}

/// 正在收听补充的任务。离开作用域时关上，没看过的话丢掉
pub struct Open;

pub fn open() -> Open {
    SAID.lock().unwrap().clear();
    OPEN.store(true, Ordering::SeqCst);
    Open
}

impl Drop for Open {
    fn drop(&mut self) {
        let mut said = SAID.lock().unwrap();
        OPEN.store(false, Ordering::SeqCst);
        said.clear();
    }
}

/// 任务执行中又说了一句。没有任务在听就返回 false，由 megaMaster 另开一个任务
pub fn say(text: &str) -> bool {
    let text = text.trim();
    let mut said = SAID.lock().unwrap();
    if text.is_empty() || text.chars().count() > 2000 || !OPEN.load(Ordering::SeqCst) {
        return false;
    }
    said.push(text.to_string());
    true
}

/// 有还没看过的话
pub fn said() -> bool {
    !SAID.lock().unwrap().is_empty()
}

pub fn take() -> Vec<String> {
    std::mem::take(&mut *SAID.lock().unwrap())
}

/// 准备结束任务：没有新的话就关上，之后说的另开任务；有就返回 false，接着做
pub fn finish() -> bool {
    let said = SAID.lock().unwrap();
    if !said.is_empty() {
        return false;
    }
    OPEN.store(false, Ordering::SeqCst);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_reach_only_a_running_task() {
        assert!(!say("没有任务"));
        let t = open();
        assert!(!said() && !say("  "));
        assert!(say(" 再加一行 ") && said());
        assert!(!finish());
        assert_eq!(take(), vec!["再加一行"]);
        assert!(finish());
        assert!(!say("已经收尾"));
        drop(t);

        let s = speaking();
        assert!(!quiet());
        drop(s);
        // 刚说完还要等这句话有着落
        assert!(!quiet());
        placed();
        // 热键的测试可能正"按着"键，稍等一下
        assert!((0..100).any(|_| quiet() || { std::thread::sleep(Duration::from_millis(10)); false }));
    }
}
