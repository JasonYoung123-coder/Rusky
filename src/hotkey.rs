//! 全局按住说话热键：低级键盘钩子（WH_KEYBOARD_LL）
//!
//! - 只看指定的一个键；按下发 Down，松开发 Up（忽略按住时的自动重复）
//! - 按住期间按了别的键（例如右 Ctrl + C），发 Interrupted：这是在用快捷键，不是要说话
//! - 忽略程序注入的按键（LLKHF_INJECTED），自己或别的自动化工具发的键不会触发
//! - 不拦截按键，原来的功能照常

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;

use tokio::sync::mpsc::UnboundedSender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    Down,
    Up,
    Interrupted,
}

/// 可选热键：(配置名, 显示名, 虚拟键码)
pub const KEYS: &[(&str, &str, u32)] = &[
    ("RightCtrl", "右 Ctrl", 0xA3),
    ("RightAlt", "右 Alt", 0xA5),
    ("F8", "F8", 0x77),
    ("F9", "F9", 0x78),
    ("F10", "F10", 0x79),
    ("ScrollLock", "Scroll Lock", 0x91),
    ("Pause", "Pause", 0x13),
];

pub fn vk_of(name: &str) -> Option<u32> {
    if name.eq_ignore_ascii_case("none") || name.is_empty() {
        return Some(0);
    }
    KEYS.iter().find(|(n, _, _)| n.eq_ignore_ascii_case(name)).map(|(_, _, vk)| *vk)
}

static TARGET_VK: AtomicU32 = AtomicU32::new(0);
static HELD: AtomicBool = AtomicBool::new(false);
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
static SINK: OnceLock<UnboundedSender<HotkeyEvent>> = OnceLock::new();

/// 换热键；0 表示关闭
pub fn set_key(vk: u32) {
    TARGET_VK.store(vk, Ordering::SeqCst);
    HELD.store(false, Ordering::SeqCst);
}

/// 说话热键正按着。钩子在按键生效之前就记下，所以不会有"键按下了但这里还不知道"的空档
pub fn held() -> bool {
    HELD.load(Ordering::SeqCst)
}

/// 按着热键时又按了别的键：是在用快捷键，不是说话
pub fn chord() -> bool {
    held() && INTERRUPTED.load(Ordering::SeqCst)
}

fn send(e: HotkeyEvent) {
    if let Some(tx) = SINK.get() {
        let _ = tx.send(e);
    }
}

/// 处理一次按键（钩子回调和单元测试共用）
fn on_key(vk: u32, down: bool, injected: bool) {
    let target = TARGET_VK.load(Ordering::Relaxed);
    if target == 0 || injected {
        return;
    }
    if vk == target {
        if down {
            if !HELD.swap(true, Ordering::SeqCst) {
                INTERRUPTED.store(false, Ordering::SeqCst);
                send(HotkeyEvent::Down);
            }
        } else if HELD.swap(false, Ordering::SeqCst) {
            send(HotkeyEvent::Up);
        }
    } else if down && HELD.load(Ordering::Relaxed) && !INTERRUPTED.swap(true, Ordering::SeqCst) {
        send(HotkeyEvent::Interrupted);
    }
}

/// 在专用线程上安装钩子并跑消息循环（低级钩子要求安装它的线程持续处理消息）
#[cfg(windows)]
pub fn install(tx: UnboundedSender<HotkeyEvent>) -> anyhow::Result<()> {
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, SetWindowsHookExW, TranslateMessage, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    unsafe extern "system" fn proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let injected = kb.flags.0 & LLKHF_INJECTED.0 != 0;
            match wparam.0 as u32 {
                WM_KEYDOWN | WM_SYSKEYDOWN => on_key(kb.vkCode, true, injected),
                WM_KEYUP | WM_SYSKEYUP => on_key(kb.vkCode, false, injected),
                _ => {}
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }

    SINK.set(tx).map_err(|_| anyhow::anyhow!("热键已经安装过"))?;
    let (ok_tx, ok_rx) = std::sync::mpsc::channel::<anyhow::Result<()>>();
    std::thread::Builder::new().name("rusky-hotkey".into()).spawn(move || unsafe {
        let module = match GetModuleHandleW(None) {
            Ok(m) => m,
            Err(e) => {
                let _ = ok_tx.send(Err(e.into()));
                return;
            }
        };
        match SetWindowsHookExW(WH_KEYBOARD_LL, Some(proc), HINSTANCE(module.0), 0) {
            Ok(_hook) => {
                let _ = ok_tx.send(Ok(()));
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Err(e) => {
                let _ = ok_tx.send(Err(anyhow::anyhow!("安装键盘钩子失败：{e}")));
            }
        }
    })?;
    ok_rx.recv().map_err(|_| anyhow::anyhow!("热键线程意外退出"))?
}

#[cfg(not(windows))]
pub fn install(_: UnboundedSender<HotkeyEvent>) -> anyhow::Result<()> {
    anyhow::bail!("全局热键只支持 Windows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hold_release_and_chord() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let _ = SINK.set(tx);
        set_key(0xA3);
        on_key(0xA3, true, false);
        on_key(0xA3, true, false); // 自动重复
        on_key(0xA3, false, false);
        on_key(0xA3, true, true); // 注入的按键
        on_key(0xA3, true, false);
        assert!(held() && !chord());
        on_key(0x43, true, false); // 右 Ctrl + C
        assert!(chord());
        on_key(0x44, true, false);
        on_key(0xA3, false, false);
        assert!(!held() && !chord());
        set_key(0);
        on_key(0xA3, true, false);
        let got: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
        assert_eq!(got, vec![HotkeyEvent::Down, HotkeyEvent::Up, HotkeyEvent::Down, HotkeyEvent::Interrupted, HotkeyEvent::Up]);
        assert_eq!(vk_of("rightalt"), Some(0xA5));
        assert_eq!(vk_of("none"), Some(0));
        assert_eq!(vk_of("Q"), None);
    }
}
