//! 即时指令：一整句话完全符合固定说法时，直接在本机执行，不经过模型。
//!
//! - 只认整句：多一个从句（"向下滚动然后点击"）、带否定（"别打开 Chrome"）都不算，照常交给听写或模型
//! - 中文说法是这里补的（Opensky 只有几条）；英文说法移植自 Opensky 的 app/commands.js、app/shortcuts.js
//!   （MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）
//! - 命中的指令照样经过安全门控：点击、输入、大多数快捷键按设置要人确认；滚动、翻页、切标签、打开固定程序不问；打开开始菜单里的程序，设成"每一步都问"时要问
//! - "再滚动一点"只在上一次即时滚动成功后的 15 秒内有效，方向沿用上一次；中间有别的指令就作废
//! - 打开程序先看下面的固定名单，再看开始菜单（`apps.rs`），不按名字去搜可执行文件

use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;

use super::apps::{self, Found};
use super::keys::{normalize_shortcut, CHORD_ONLY};
use super::safety::Step;

/// 一格滚轮（Windows 的 WHEEL_DELTA）大约滚动的像素，Opensky 的滚动距离按这个换成格数
const WHEEL: f64 = 120.0;
const SCROLL: f64 = 600.0;
const SCROLL_BIT: f64 = 200.0;
const SCROLL_MAX: f64 = 2400.0;
const FOLLOW_UP: Duration = Duration::from_secs(15);

/// 能打开的程序和文件夹：名字 → (中文名, 打开的目标, 参数)
pub const APPS: &[(&str, &str, &str, &str)] = &[
    ("calculator", "计算器", "calc.exe", ""),
    ("notepad", "记事本", "notepad.exe", ""),
    ("files", "文件资源管理器", "explorer.exe", ""),
    ("settings", "系统设置", "ms-settings:", ""),
    ("browser", "浏览器", "https://www.bing.com", ""),
    ("chrome", "Chrome", "chrome.exe", ""),
    ("edge", "Edge", "microsoft-edge:", ""),
    ("calendar", "日历", "outlookcal:", ""),
    ("mail", "邮件", "mailto:", ""),
    ("camera", "相机", "microsoft.windows.camera:", ""),
    ("downloads", "下载文件夹", "explorer.exe", "shell:Downloads"),
    ("documents", "文档文件夹", "explorer.exe", "shell:Personal"),
    ("desktop", "桌面文件夹", "explorer.exe", "shell:Desktop"),
    ("pictures", "图片文件夹", "explorer.exe", "shell:My Pictures"),
    ("videos", "视频文件夹", "explorer.exe", "shell:My Video"),
];
const FOLDERS: &[&str] = &["downloads", "documents", "desktop", "pictures", "videos"];

/// 程序名 → (打开的目标, 参数)
pub fn open_target(name: &str) -> Option<(&'static str, &'static str)> {
    APPS.iter().find(|a| a.0 == name).map(|a| (a.2, a.3))
}

/// 模型写的程序名 → 名单里的代号。中文任务里它常写"记事本"而不是 notepad；认不出返回 None，名单不变
pub fn app_id(name: &str) -> Option<&'static str> {
    let name = name.trim().to_lowercase();
    // 偶尔会把代号和中文名写在一起："calculator (计算器)"，两边指的是同一个才认
    if let Some((id, label)) = name.strip_suffix([')', '）']).and_then(|n| n.split_once(['(', '（'])) {
        return one_name(id).filter(|a| one_name(label) == Some(a));
    }
    one_name(&name)
}

fn one_name(name: &str) -> Option<&'static str> {
    let name = name.trim();
    let bare = name.strip_suffix(".exe").unwrap_or(name);
    let english = en_app(bare);
    let listed = |n: &str| APPS.iter().find(|a| a.0 == n || a.1.to_lowercase() == n).map(|a| a.0);
    listed(bare).or_else(|| zh_app(bare)).or_else(|| listed(&english))
}

/// 把步骤里要打开的程序名统一成代号，不在固定名单里的换成开始菜单里的全名，后面的校验、审批文字和防重复都按代号来
pub fn name_apps(steps: &mut [Step]) {
    for s in steps.iter_mut().filter(|s| s.action == "open") {
        if let Some(id) = s.text.as_deref().and_then(app_id) {
            s.text = Some(id.into());
        } else if let Some(Found::One(app)) = s.text.as_deref().map(apps::find) {
            s.text = Some(app.name);
        }
    }
}

/// 一条命中的指令：要执行的一步 + 给人看的中文说明
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    pub step: Step,
    pub label: String,
}

fn press(chord: &str) -> Step {
    Step { action: "press".into(), text: Some(chord.into()), ..Default::default() }
}
fn scroll(px: f64) -> Step {
    Step { action: "scroll".into(), dy: Some(px / WHEEL), ..Default::default() }
}
fn act(action: &str) -> Step {
    Step { action: action.into(), ..Default::default() }
}
fn numbers(what: &str) -> Step {
    Step { action: "numbers".into(), text: Some(what.into()), ..Default::default() }
}
fn pick(n: u32) -> Step {
    Step { action: "pick".into(), text: Some(n.to_string()), ..Default::default() }
}
fn open(name: &str) -> Step {
    Step { action: "open".into(), text: Some(name.into()), ..Default::default() }
}
fn re(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// 快捷键 → 中文说明
const CHORDS: &[(&str, &str)] = &[
    ("primary+t", "新建标签页"),
    ("ctrl+tab", "下一个标签页"),
    ("ctrl+shift+tab", "上一个标签页"),
    ("primary+9", "最后一个标签页"),
    ("primary+shift+t", "重新打开关闭的标签页"),
    ("primary+l", "选中地址栏"),
    ("primary+f", "页内查找"),
    ("primary+=", "放大"),
    ("primary+-", "缩小"),
    ("primary+0", "恢复默认缩放"),
    ("pagedown", "向下翻页"),
    ("pageup", "向上翻页"),
    ("primary+a", "全选"),
    ("primary+c", "复制选中内容"),
    ("primary+b", "加粗"),
    ("primary+i", "斜体"),
    ("primary+u", "下划线"),
    ("alt+left", "后退"),
    ("alt+right", "前进"),
    ("alt+tab", "切换程序"),
    ("ctrl+home", "滚动到顶部"),
    ("ctrl+end", "滚动到底部"),
    ("home", "光标移到行首"),
    ("end", "光标移到行尾"),
    ("shift+home", "选到行首"),
    ("shift+end", "选到行尾"),
    ("ctrl+shift+left", "选中前一个词"),
    ("ctrl+shift+right", "选中后一个词"),
    ("left", "按向左键"),
    ("right", "按向右键"),
    ("up", "按向上键"),
    ("down", "按向下键"),
];

/// 给人看的中文说明
pub fn label(step: &Step) -> String {
    let text = step.text.as_deref().unwrap_or("");
    match step.action.as_str() {
        "scroll" => {
            let dy = step.dy.unwrap_or(0.0);
            let dir = if dy > 0.0 { "向下" } else { "向上" };
            if (dy.abs() * WHEEL - SCROLL_BIT).abs() < 1.0 { format!("{dir}滚动一点") } else { format!("{dir}滚动") }
        }
        "press" => {
            if let Some(c) = text.strip_prefix("primary+").and_then(|n| n.parse::<u8>().ok()).filter(|n| (1..=8).contains(n)) {
                return format!("切到第 {c} 个标签页");
            }
            CHORDS.iter().find(|c| c.0 == text).map(|c| c.1.to_string()).unwrap_or_else(|| format!("按 {}", pretty_chord(text)))
        }
        "type" => "输入文字".into(),
        "click" => "在鼠标位置点击".into(),
        "double_click" => "在鼠标位置双击".into(),
        "right_click" => "在鼠标位置右键点击".into(),
        "open" => format!("打开{}", APPS.iter().find(|a| a.0 == text).map(|a| a.1).unwrap_or(text)),
        "numbers" => if text == "show" { "显示编号".into() } else { "隐藏编号".into() },
        "pick" => format!("点击编号 {text}"),
        "drag" => "按住鼠标拖动".into(),
        "sketch" => "用鼠标画图".into(),
        "label" => "标注文字".into(),
        "point" => "指出控件".into(),
        other => other.into(),
    }
}

fn pretty_chord(chord: &str) -> String {
    chord
        .split('+')
        .map(|k| match k {
            "primary" | "ctrl" => "Ctrl".to_string(),
            "alt" => "Alt".into(),
            "shift" => "Shift".into(),
            "meta" => "Win".into(),
            "enter" => "回车".into(),
            "escape" => "Esc".into(),
            "space" => "空格".into(),
            "backspace" => "退格".into(),
            "delete" => "Delete".into(),
            k if k.len() == 1 => k.to_uppercase(),
            k => {
                let mut c = k.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
        })
        .collect::<Vec<_>>()
        .join("+")
}

// ---------------- 英文（移植 Opensky） ----------------

static EN_PREFIX: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [re(r"(?i)^(?:hey,?\s+)?(?:open\s*sky|rusky),?\s+"), re(r"(?i)^(?:please,?\s+)?(?:can|could)\s+you\s+"), re(r"(?i)^please,?\s+")]
});

fn without_prefix(input: &str) -> String {
    let mut s = input.to_string();
    for r in EN_PREFIX.iter() {
        s = r.replace(&s, "").into_owned();
    }
    s
}

/// 英文口语归一："Hey Rusky, could you scroll down, please?" → "scroll down"
fn spoken(input: &str) -> String {
    static END: LazyLock<Regex> = LazyLock::new(|| re(r"[.!?]+$"));
    static SPACES: LazyLock<Regex> = LazyLock::new(|| re(r"\s+"));
    static PLEASE: LazyLock<Regex> = LazyLock::new(|| re(r",? please$"));
    let lower = input.trim().to_lowercase();
    let text = SPACES.replace_all(END.replace(&lower, "").trim(), " ").into_owned();
    PLEASE.replace(&without_prefix(&text), "").into_owned()
}

const EN_KEYS: &[(&str, &str)] = &[
    ("new tab", "primary+t"), ("open a new tab", "primary+t"), ("open new tab", "primary+t"),
    ("next tab", "ctrl+tab"), ("previous tab", "ctrl+shift+tab"), ("last tab", "primary+9"),
    ("reopen closed tab", "primary+shift+t"), ("reopen the last tab", "primary+shift+t"),
    ("address bar", "primary+l"), ("select the address bar", "primary+l"), ("focus the address bar", "primary+l"),
    ("find on page", "primary+f"), ("find on this page", "primary+f"),
    ("zoom in", "primary+="), ("zoom out", "primary+-"), ("reset zoom", "primary+0"), ("actual size", "primary+0"),
    ("page down", "pagedown"), ("page up", "pageup"),
    ("select all", "primary+a"),
    ("copy selection", "primary+c"), ("copy the selection", "primary+c"), ("copy selected text", "primary+c"),
    ("bold the selection", "primary+b"), ("bold selected text", "primary+b"),
    ("italicize the selection", "primary+i"), ("italicize selected text", "primary+i"),
    ("underline the selection", "primary+u"), ("underline selected text", "primary+u"),
    // 以下在 Opensky 里分 Mac / 其他，这里只用 Windows 的写法
    ("go back", "alt+left"), ("go forward", "alt+right"), ("switch apps", "alt+tab"),
    ("scroll to the top", "ctrl+home"), ("scroll to the bottom", "ctrl+end"),
    ("start of line", "home"), ("end of line", "end"),
    ("select to the start of the line", "shift+home"), ("select to the end of the line", "shift+end"),
    ("select previous word", "ctrl+shift+left"), ("select next word", "ctrl+shift+right"),
];

const EN_ALIASES: &[(&str, &str)] = &[
    ("safari", "browser"), ("web browser", "browser"), ("default browser", "browser"),
    ("google chrome", "chrome"), ("microsoft edge", "edge"),
    ("finder", "files"), ("file explorer", "files"), ("explorer", "files"),
    ("system settings", "settings"), ("system preferences", "settings"),
    ("notes", "notepad"), ("textedit", "notepad"),
];

fn en_app(name: &str) -> String {
    let name = name.trim().trim_end_matches(".app");
    EN_ALIASES.iter().find(|a| a.0 == name).map(|a| a.1).unwrap_or(name).to_string()
}

fn english(input: &str) -> Option<Step> {
    static TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)^type (.+)$"));
    static OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"^open (?:up )?(?:(?:my|the) )?([a-z ]+?)(?: (app|folder))?$"));
    static RELATIVE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:go|switch) to (?:the )?((?:next|previous|last) tab)$"));
    static TAB: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:go to |switch to )?tab ([1-9])$"));
    static ARROW: LazyLock<Regex> = LazyLock::new(|| re(r"^press (?:the )?(left|right|up|down) arrow(?: key)?$"));
    static SCROLL_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^scroll (up|down)(?: (a (?:little(?: bit)?|bit)(?: more)?|more|again|\d+))?$")
    });
    static CLICKS: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:right|double)[ -]click$"));
    static PRESS: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)^press (.+)$"));

    if let Some(c) = TYPE.captures(input.trim_start()) {
        if !c[1].trim().is_empty() {
            return Some(Step { action: "type".into(), text: Some(c[1].to_string()), ..Default::default() });
        }
    }
    let text = spoken(input);
    if let Some(c) = OPEN.captures(&text) {
        let name = en_app(&c[1]);
        let kind = c.get(2).map(|m| m.as_str());
        let folder = FOLDERS.contains(&name.as_str());
        if (folder && kind != Some("app")) || (!folder && kind != Some("folder") && open_target(&name).is_some()) {
            return Some(open(&name));
        }
    }
    if let Some(c) = EN_KEYS.iter().find(|k| k.0 == text) {
        return Some(press(c.1));
    }
    if let Some(c) = RELATIVE.captures(&text) {
        return EN_KEYS.iter().find(|k| k.0 == &c[1]).map(|k| press(k.1));
    }
    if let Some(c) = TAB.captures(&text) {
        return Some(press(&format!("primary+{}", &c[1])));
    }
    if let Some(c) = ARROW.captures(&text) {
        return Some(press(&c[1]));
    }
    if let Some(c) = SCROLL_RE.captures(&text) {
        let amount = c.get(2).map(|m| m.as_str());
        let px = match amount {
            Some(a) if a.starts_with("a ") => SCROLL_BIT,
            None | Some("more") | Some("again") => SCROLL,
            Some(n) => n.parse::<f64>().ok().filter(|n| *n > 0.0 && *n <= SCROLL_MAX)?,
        };
        return Some(scroll(if &c[1] == "up" { -px } else { px }));
    }
    if CLICKS.is_match(&text) {
        return Some(act(if text.starts_with("right") { "right_click" } else { "double_click" }));
    }
    if text == "click" {
        return Some(act("click"));
    }
    // 按键：原文、去掉客套话的原文（保留标点键）、口语归一后的，依次试；校验不过的不算
    let spaced = input.trim().split_whitespace().collect::<Vec<_>>().join(" ");
    for candidate in [input.trim().to_string(), without_prefix(&spaced), text] {
        if let Some(c) = PRESS.captures(&candidate) {
            let chord = normalize_shortcut(&c[1]);
            if CHORD_ONLY.is_match(&chord) {
                return Some(press(&chord));
            }
        }
    }
    None
}

// ---------------- 中文 ----------------

/// 繁体字 → 简体字（只收指令里会出现的字）
const TRADITIONAL: &[(char, char)] = &[
    ('滾', '滚'), ('動', '动'), ('開', '开'), ('啟', '启'), ('標', '标'), ('籤', '签'), ('頁', '页'), ('鍵', '键'),
    ('選', '选'), ('複', '复'), ('製', '制'), ('個', '个'), ('關', '关'), ('閉', '闭'), ('復', '复'), ('後', '后'),
    ('換', '换'), ('體', '体'), ('線', '线'), ('尋', '寻'), ('進', '进'), ('點', '点'), ('擊', '击'), ('頂', '顶'),
    ('際', '际'), ('縮', '缩'), ('計', '计'), ('機', '机'), ('瀏', '浏'), ('覽', '览'), ('載', '载'), ('檔', '档'),
    ('圖', '图'), ('視', '视'), ('頻', '频'), ('設', '设'), ('輸', '输'), ('應', '应'), ('啓', '启'), ('邊', '边'),
    ('裡', '里'), ('裏', '里'), ('網', '网'), ('筆', '笔'), ('電', '电'), ('腦', '脑'), ('統', '统'), ('歷', '历'),
    ('郵', '邮'), ('話', '话'), ('剛', '刚'), ('尾', '尾'), ('貼', '贴'), ('劃', '划'), ('鈕', '钮'), ('單', '单'),
    ('繼', '继'), ('續', '续'), ('隻', '只'), ('這', '这'), ('畫', '画'), ('號', '号'), ('碼', '码'),
    ('顯', '显'), ('編', '编'), ('隱', '隐'), ('標', '标'), ('註', '注'), ('鈕', '钮'),
];

/// 去掉空白、句末标点、客套话，繁体转简体。"请帮我向下滚动一下吧。" → "向下滚动一下"
fn zh_tidy(input: &str) -> String {
    static EDGE: LazyLock<Regex> = LazyLock::new(|| re(r"^[，,。.!！?？、~～\s]+|[，,。.!！?？、~～\s]+$"));
    static POLITE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:请你?|麻烦你?|帮我|帮忙|给我|你)+"));
    static TAIL: LazyLock<Regex> = LazyLock::new(|| re(r"(?:一下|吧|呀|啊|呢|好吗|可以吗|谢谢)+$"));
    let t: String = input.chars().map(|c| TRADITIONAL.iter().find(|t| t.0 == c).map(|t| t.1).unwrap_or(c)).collect();
    let t = t.replace("捲动", "滚动");
    let t = EDGE.replace_all(&t, "").to_lowercase();
    let t: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    // 汉字之间的空格去掉，英文单词之间的留一个
    let compact: String = {
        let chars: Vec<char> = t.chars().collect();
        chars
            .iter()
            .enumerate()
            .filter(|(i, c)| {
                let between_words = *i > 0 && *i + 1 < chars.len() && chars[i - 1].is_ascii_alphanumeric() && chars[i + 1].is_ascii_alphanumeric();
                **c != ' ' || between_words
            })
            .map(|(_, c)| *c)
            .collect()
    };
    let t = POLITE.replace(&compact, "").into_owned();
    let t = TAIL.replace(&t, "").into_owned();
    EDGE.replace_all(&t, "").into_owned()
}

fn zh_digit(s: &str) -> Option<u32> {
    s.parse().ok().or_else(|| "一二三四五六七八九".chars().position(|c| s == c.to_string()).map(|i| i as u32 + 1))
}

fn zh_app(name: &str) -> Option<&'static str> {
    let name = name.trim();
    let n = name.strip_suffix("文件夹").or_else(|| name.strip_suffix("目录")).unwrap_or(name);
    let n = n.strip_suffix("应用").or_else(|| n.strip_suffix("程序")).or_else(|| n.strip_suffix("软件")).unwrap_or(n);
    let n = n.strip_prefix("我的").unwrap_or(n);
    Some(match n {
        "计算器" | "计算机" => "calculator",
        "记事本" => "notepad",
        "文件资源管理器" | "资源管理器" | "文件管理器" | "此电脑" | "电脑" => "files",
        "设置" | "系统设置" | "windows设置" | "windows 设置" => "settings",
        "浏览器" | "默认浏览器" => "browser",
        "chrome" | "google chrome" | "谷歌浏览器" | "谷歌" => "chrome",
        "edge" | "microsoft edge" | "edge浏览器" | "微软浏览器" => "edge",
        "日历" => "calendar",
        "邮件" | "邮箱" => "mail",
        "相机" | "摄像头" => "camera",
        "下载" => "downloads",
        "文档" => "documents",
        "桌面" if name.contains("文件夹") || name.contains("目录") => "desktop",
        "图片" | "照片" => "pictures",
        "视频" => "videos",
        _ => return None,
    })
}

/// 中文的键名 → 组合键里的写法
fn zh_keys(s: &str) -> String {
    let mut t = s.to_lowercase();
    for (a, b) in [
        ("回车", "enter"), ("确认键", "enter"), ("空格", "space"), ("退格", "backspace"), ("删除", "delete"),
        ("制表", "tab"), ("退出", "escape"), ("左", "left"), ("右", "right"), ("上", "up"), ("下", "down"),
        ("加", "+"), ("和", "+"),
    ] {
        t = t.replace(a, &format!(" {b} "));
    }
    // 修饰键和后面的键之间只用空格隔开时，也当作组合键
    let parts: Vec<&str> = t.split(|c: char| c == '+' || c.is_whitespace()).filter(|p| !p.is_empty()).collect();
    parts.join("+")
}

fn chinese(input: &str) -> Option<Step> {
    static TYPE: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)^(?:请|帮我)?(?:输入|打字|键入)(?:文字|内容)?[：:，,\s]+(.+)$"));
    static PRESS: LazyLock<Regex> = LazyLock::new(|| re(r"^按(?:下|一下)?(.+?)键?$"));
    static SCROLL_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^(?:向|往)?(下|上)(?:滚动|滚|滑动|滑|翻)(?:(一点点|一点|一些|点|些)|一下|(\d+))?$")
    });
    static EDGE_RE: LazyLock<Regex> = LazyLock::new(|| {
        re(r"^(?:滚动|滚|回|跳|翻|移)?(?:到|至)(?:页面|网页)?的?(顶部|顶端|最上面|最上边|最上方|开头|最前面|底部|底端|最下面|最下边|最下方|最底下|结尾|最后面)$")
    });
    static PAGE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:(?:向|往)?(下|上)翻一?页|翻页)$"));
    static ARROW: LazyLock<Regex> = LazyLock::new(|| re(r"^按(?:下|一下)?(?:向([左右上下])|([左右上下])方向|方向键?([左右上下]))键?$"));
    static NEW_TAB: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:新建|新开|打开|开)(?:一个)?(?:新的?)?标签页?$|^新标签页?$"));
    static NEAR_TAB: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:切到|切换到|去|到|转到|跳到)?(下|上|前|后)一?个标签页?$"));
    static LAST_TAB: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:切到|切换到|去|到|转到|跳到)?最后一?个标签页?$"));
    static NTH_TAB: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:切到|切换到|去|到|转到|跳到|打开)?第([1-8一二三四五六七八])个标签页?$"));
    static REOPEN: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:重新打开|恢复|找回)(?:刚才|刚刚|最近)?(?:关闭|关掉)?的?标签页?$"));
    static FIND: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:在)?(?:页面|网页|本页|页)(?:里|上|中|内)?查找$|^查找$"));
    static ZOOM_IN: LazyLock<Regex> = LazyLock::new(|| re(r"^放大(?:页面|网页)?$"));
    static ZOOM_OUT: LazyLock<Regex> = LazyLock::new(|| re(r"^缩小(?:页面|网页)?$"));
    static ZOOM_RESET: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:恢复|重置|还原)(?:默认|原始)?(?:缩放|大小|比例)$|^实际大小$"));
    static COPY: LazyLock<Regex> = LazyLock::new(|| re(r"^复制(?:选中|选定)?的?(?:内容|文字|文本)?$"));
    static STYLE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:把选中的?(?:内容|文字)?)?(加粗|变粗|斜体|变斜体|设为斜体|加下划线|下划线)$"));
    static CARET: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:光标)?(?:移到|移动到|跳到|到|回到)?(行首|行尾)$"));
    static SELECT_LINE: LazyLock<Regex> = LazyLock::new(|| re(r"^选(?:中|择)?到(行首|行尾)$"));
    static SELECT_WORD: LazyLock<Regex> = LazyLock::new(|| re(r"^选(?:中|择)?(上|前|下|后)一个?(?:词|单词)$"));
    static OPEN_RE: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:打开|开启|启动)(?:一下)?(.+)$"));

    let raw = input.trim();
    if let Some(c) = TYPE.captures(raw) {
        if !c[1].trim().is_empty() {
            return Some(Step { action: "type".into(), text: Some(c[1].to_string()), ..Default::default() });
        }
    }
    let t = zh_tidy(input);
    if t.is_empty() {
        return None;
    }
    if let Some(c) = SCROLL_RE.captures(&t) {
        let px = if c.get(2).is_some() {
            SCROLL_BIT
        } else if let Some(n) = c.get(3) {
            n.as_str().parse::<f64>().ok().filter(|n| *n > 0.0 && *n <= SCROLL_MAX)?
        } else {
            SCROLL
        };
        return Some(scroll(if &c[1] == "上" { -px } else { px }));
    }
    if let Some(c) = EDGE_RE.captures(&t) {
        let top = matches!(&c[1], "顶部" | "顶端" | "最上面" | "最上边" | "最上方" | "开头" | "最前面");
        return Some(press(if top { "ctrl+home" } else { "ctrl+end" }));
    }
    if t == "回到顶部" {
        return Some(press("ctrl+home"));
    }
    if let Some(c) = PAGE.captures(&t) {
        return Some(press(if c.get(1).is_some_and(|m| m.as_str() == "上") { "pageup" } else { "pagedown" }));
    }
    if let Some(c) = ARROW.captures(&t) {
        let d = c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str()).unwrap_or("");
        return Some(press(match d {
            "左" => "left",
            "右" => "right",
            "上" => "up",
            _ => "down",
        }));
    }
    if NEW_TAB.is_match(&t) {
        return Some(press("primary+t"));
    }
    if let Some(c) = NEAR_TAB.captures(&t) {
        return Some(press(if matches!(&c[1], "下" | "后") { "ctrl+tab" } else { "ctrl+shift+tab" }));
    }
    if LAST_TAB.is_match(&t) {
        return Some(press("primary+9"));
    }
    if let Some(c) = NTH_TAB.captures(&t) {
        return Some(press(&format!("primary+{}", zh_digit(&c[1])?)));
    }
    if REOPEN.is_match(&t) {
        return Some(press("primary+shift+t"));
    }
    let fixed = match t.as_str() {
        "后退" | "返回上一页" | "回到上一页" | "网页后退" => Some("alt+left"),
        "前进" | "网页前进" => Some("alt+right"),
        "地址栏" | "选中地址栏" | "定位到地址栏" | "跳到地址栏" | "到地址栏" => Some("primary+l"),
        "全选" | "选中全部" | "全部选中" => Some("primary+a"),
        "切换程序" | "切换应用" | "切换窗口" => Some("alt+tab"),
        _ => None,
    };
    if let Some(chord) = fixed {
        return Some(press(chord));
    }
    if FIND.is_match(&t) {
        return Some(press("primary+f"));
    }
    if ZOOM_IN.is_match(&t) {
        return Some(press("primary+="));
    }
    if ZOOM_OUT.is_match(&t) {
        return Some(press("primary+-"));
    }
    if ZOOM_RESET.is_match(&t) {
        return Some(press("primary+0"));
    }
    if COPY.is_match(&t) {
        return Some(press("primary+c"));
    }
    if let Some(c) = STYLE.captures(&t) {
        return Some(press(match &c[1] {
            "加粗" | "变粗" => "primary+b",
            "加下划线" | "下划线" => "primary+u",
            _ => "primary+i",
        }));
    }
    if let Some(c) = CARET.captures(&t) {
        return Some(press(if &c[1] == "行首" { "home" } else { "end" }));
    }
    if let Some(c) = SELECT_LINE.captures(&t) {
        return Some(press(if &c[1] == "行首" { "shift+home" } else { "shift+end" }));
    }
    if let Some(c) = SELECT_WORD.captures(&t) {
        return Some(press(if matches!(&c[1], "上" | "前") { "ctrl+shift+left" } else { "ctrl+shift+right" }));
    }
    match t.as_str() {
        "点击" | "单击" | "点一下" | "点" => return Some(act("click")),
        "双击" => return Some(act("double_click")),
        "右键" | "右击" | "右键点击" | "点右键" | "右键单击" | "点击右键" => return Some(act("right_click")),
        _ => {}
    }
    if let Some(c) = OPEN_RE.captures(&t) {
        if let Some(name) = zh_app(&c[1]) {
            return Some(open(name));
        }
        if let Found::One(app) = apps::find(&c[1]) {
            return Some(open(&app.name));
        }
    }
    if let Some(c) = PRESS.captures(&t) {
        // "按左键""按右键"多半是说鼠标键，不当成方向键
        if matches!(&c[1], "左" | "右" | "上" | "下" | "中" | "鼠标左" | "鼠标右") {
            return None;
        }
        let chord = normalize_shortcut(&zh_keys(&c[1]));
        if CHORD_ONLY.is_match(&chord) {
            return Some(press(&chord));
        }
    }
    None
}

// ---------------- 编号、标注、指出（用浮层） ----------------

const EN_NUMBERS: [&str; 20] = [
    "zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen",
    "fifteen", "sixteen", "seventeen", "eighteen", "nineteen",
];

/// 1–48 的英文读法
fn en_number(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    let s = s.replace('-', " ");
    if let Some(i) = EN_NUMBERS.iter().position(|w| *w == s) {
        return Some(i as u32);
    }
    let tens = ["twenty", "thirty", "forty"];
    let mut parts = s.split(' ');
    let first = parts.next()?;
    let t = tens.iter().position(|w| *w == first)? as u32 * 10 + 20;
    match parts.next() {
        None => Some(t),
        Some(one) => EN_NUMBERS[1..10].iter().position(|w| *w == one).map(|i| t + i as u32 + 1).filter(|_| parts.next().is_none()),
    }
}

/// 中文数字：一、十二、二十三、四十八，也认阿拉伯数字
fn zh_number(s: &str) -> Option<u32> {
    if let Ok(n) = s.parse::<u32>() {
        return Some(n);
    }
    let digit = |c: char| "零一二三四五六七八九".chars().position(|d| d == c).map(|i| i as u32);
    let chars: Vec<char> = s.chars().collect();
    match chars.as_slice() {
        [c] if *c == '十' => Some(10),
        [c] => digit(*c),
        ['十', one] => Some(10 + digit(*one)?),
        [ten, '十'] => Some(digit(*ten)? * 10),
        [ten, '十', one] => Some(digit(*ten)? * 10 + digit(*one)?),
        _ => None,
    }
}

/// 编号：显示、隐藏、点击编号 N。号码不对的返回 pick(0)，由调用方提示"没有这个编号"，绝不去猜
fn number_command(input: &str) -> Option<Step> {
    static ZH_PICK: LazyLock<Regex> = LazyLock::new(|| re(r"^点击编号\s*(.*)$"));
    static EN_PICK: LazyLock<Regex> = LazyLock::new(|| re(r"^click (?:number )?(.+)$"));
    let t = zh_tidy(input);
    match t.as_str() {
        "显示编号" | "show numbers" | "show the numbers" => return Some(numbers("show")),
        "隐藏编号" | "hide numbers" | "hide the numbers" => return Some(numbers("hide")),
        _ => {}
    }
    if let Some(c) = ZH_PICK.captures(&t) {
        let n = zh_number(c[1].trim()).filter(|n| (1..=48).contains(n)).unwrap_or(0);
        return Some(pick(n));
    }
    let en = spoken(input);
    if let Some(c) = EN_PICK.captures(&en) {
        if let Some(n) = en_number(&c[1]) {
            return Some(pick(if (1..=48).contains(&n) { n } else { 0 }));
        }
        if en.starts_with("click number ") {
            return Some(pick(0));
        }
    }
    None
}

/// 标注：在屏幕中间偏上显示一段文字（和 Opensky 的 label 一样）
fn label_command(input: &str) -> Option<Step> {
    static ZH: LazyLock<Regex> = LazyLock::new(|| re(r"(?s)^(?:请|帮我)?(?:标注|显示文字|显示标签)[：:，,\s]+(.+)$"));
    static EN: LazyLock<Regex> = LazyLock::new(|| re(r"(?is)^label (.+)$"));
    let raw = input.trim();
    let c = ZH.captures(raw).or_else(|| EN.captures(raw))?;
    let text = c[1].trim();
    (!text.is_empty() && text.chars().count() <= 200)
        .then(|| Step { action: "label".into(), x: Some(500.0), y: Some(400.0), text: Some(text.into()), ..Default::default() })
}

/// 指出某个控件："指出静音按钮"、"point to the Search button"（具体规则在 map::point_target）
fn point_command(input: &str) -> Option<Step> {
    let t = input.trim();
    super::map::point_target(t, "auto").map(|_| Step { action: "point".into(), text: Some(t.into()), ..Default::default() })
}

/// 不看上下文的匹配：认不出返回 None
pub fn local(input: &str) -> Option<Command> {
    let step = number_command(input)
        .or_else(|| label_command(input))
        .or_else(|| point_command(input))
        .or_else(|| chinese(input))
        .or_else(|| english(input))?;
    Some(Command { label: label(&step), step })
}

// ---------------- "再滚动一点" ----------------

static PREVIOUS: Mutex<Option<(Instant, f64)>> = Mutex::new(None);

/// 跟上一次即时滚动的方向走的说法：Some(像素) 或 None
fn follow_up(input: &str) -> Option<(f64, Option<f64>)> {
    static ZH: LazyLock<Regex> = LazyLock::new(|| re(r"^再(?:滚动|滚|滑|往(下|上)|多)?(一点点|一点|一些|点)$|^(?:继续|接着|再)(?:滚动|滚|滑)$"));
    let en = spoken(input);
    if matches!(en.as_str(), "a little more" | "a bit more" | "scroll a little more") {
        return Some((SCROLL_BIT, None));
    }
    let t = zh_tidy(input);
    let c = ZH.captures(&t)?;
    let px = if c.get(2).is_some() { SCROLL_BIT } else { SCROLL };
    let dir = c.get(1).map(|m| if m.as_str() == "上" { -1.0 } else { 1.0 });
    Some((px, dir))
}

/// "打开画图软件，给我画一个雪人"：打开一个认得的程序，再接着做别的。返回那个程序的名字。
/// 在 megaMaster 的输入框里说话时，靠它分清是要操作电脑还是在听写，所以文件夹和设置（"打开设置，把主题改成深色"
/// 更像是说给 Agent 的）不算
pub fn opens_then(input: &str) -> Option<String> {
    static OPEN: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:先)?(?:打开|开启|启动)(?:一下)?(.+)$"));
    static NEXT: LazyLock<Regex> = LazyLock::new(|| re(r"^(?:[，,、。；;\s]+|然后|接着|之后|以后|随后|并且|并|再|后|给我|帮我|替我|来)+(.+)$"));
    let t = zh_tidy(input);
    let rest: Vec<char> = OPEN.captures(&t)?[1].chars().take(200).collect();
    let known = |name: &str| match zh_app(name) {
        Some(id) => (id != "settings" && !FOLDERS.contains(&id)).then(|| id.to_string()),
        None => match apps::find(name) {
            Found::One(a) => Some(a.name),
            _ => None,
        },
    };
    (2..rest.len().min(24)).find_map(|i| {
        let then: String = rest[i..].iter().collect();
        NEXT.captures(&then).filter(|c| c[1].chars().count() >= 2)?;
        known(&rest[..i].iter().collect::<String>())
    })
}

/// 带"再滚动一点"的匹配。每次调用都会清掉上一次的方向
pub fn matches(input: &str) -> Option<Command> {
    matches_at(input, Instant::now())
}

fn matches_at(input: &str, now: Instant) -> Option<Command> {
    let previous = PREVIOUS.lock().unwrap().take();
    if let Some((at, direction)) = previous {
        if now.duration_since(at) < FOLLOW_UP {
            if let Some((px, dir)) = follow_up(input) {
                let step = scroll(dir.unwrap_or(direction) * px);
                return Some(Command { label: label(&step), step });
            }
        }
    }
    local(input)
}

/// 一次即时滚动成功之后调用，记下方向
pub fn completed(step: &Step) {
    completed_at(step, Instant::now());
}

fn completed_at(step: &Step, now: Instant) {
    if step.action == "scroll" {
        if let Some(dy) = step.dy.filter(|d| *d != 0.0) {
            *PREVIOUS.lock().unwrap() = Some((now, dy.signum()));
        }
    }
}

/// 有别的任务或停止时作废
pub fn reset() {
    *PREVIOUS.lock().unwrap() = None;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(input: &str) -> Option<Step> {
        local(input).map(|c| c.step)
    }

    #[test]
    fn opening_an_app_and_then_doing_something_is_a_task() {
        for (said, app) in [
            ("打开记事本，写一行今天的日期。", "notepad"),
            ("请帮我打开QQ音乐然后放一首歌", "QQ音乐"),
            ("先打开百度云盘，再找到昨天的文件", "百度网盘"),
            ("打开剪映给我剪一段视频", "剪映专业版"),
            ("打开计算器算一下", "-"),
            ("打开百度网盘。", "-"),
            ("打开设置，把主题改成深色", "-"),
            ("打开文档，把第二段改掉", "-"),
            ("打开登录页面，加一个按钮", "-"),
            ("打开终端，运行测试", "-"),
            ("别打开记事本，直接写", "-"),
            ("把记事本打开，然后写一行字", "-"),
        ] {
            assert_eq!(opens_then(said).as_deref().unwrap_or("-"), app, "{said}");
        }
    }
    fn pressed(input: &str) -> Option<String> {
        step(input).filter(|s| s.action == "press").and_then(|s| s.text)
    }
    fn scrolled(input: &str) -> Option<f64> {
        step(input).filter(|s| s.action == "scroll").and_then(|s| s.dy).map(|d| (d * WHEEL).round())
    }

    #[test]
    fn english_apps_and_folders_with_polite_prefixes() {
        for (input, name) in [
            ("Hey Rusky, can you open Chrome?", "chrome"),
            ("Opensky, please open my Downloads folder.", "downloads"),
            ("Open the desktop", "desktop"),
            ("Could you open pictures, please?", "pictures"),
            ("open videos", "videos"),
            ("Open Safari", "browser"),
            ("open Google Chrome", "chrome"),
            ("Open up File Explorer.", "files"),
            ("open the calculator app", "calculator"),
            ("Can you open System Settings?", "settings"),
            ("open up my downloads", "downloads"),
        ] {
            assert_eq!(step(input), Some(open(name)), "{input}");
        }
        for input in [
            "open ../Documents", "open the chrome folder", "open https://example.com", "don't open Chrome",
            "open the downloads app", "open the safari folder", "open app", "open up", "open google chrome and safari",
            "click and scroll down", "press enter then click", "Please don't press primary+.", "Please can you not open Chrome",
            "Please press primary+. then click", "Could you press primary+", "scroll more", "scroll up if needed",
            "open downloads and erase them", "double click the second one", "open my work folder",
            "scroll down, then go back up", "go to the next tab and close it", "switch to the previous tab if it is open",
        ] {
            assert_eq!(step(input), None, "{input}");
        }
    }

    #[test]
    fn english_shortcuts_scrolls_and_keys() {
        assert_eq!(pressed("Open a new tab"), Some("primary+t".into()));
        assert_eq!(pressed("go to the next tab"), Some("ctrl+tab".into()));
        assert_eq!(pressed("switch to tab 3"), Some("primary+3".into()));
        assert_eq!(pressed("zoom in"), Some("primary+=".into()));
        assert_eq!(pressed("go back"), Some("alt+left".into()));
        assert_eq!(pressed("press the left arrow key"), Some("left".into()));
        assert_eq!(pressed("press Control + Shift + T"), Some("ctrl+shift+t".into()));
        assert_eq!(pressed("Please press primary+."), Some("primary+.".into()));
        assert_eq!(pressed("press ctrl+enter+"), None);
        assert_eq!(scrolled("scroll down"), Some(600.0));
        assert_eq!(scrolled("Scroll up 400."), Some(-400.0));
        assert_eq!(scrolled("scroll down a bit"), Some(200.0));
        assert_eq!(scrolled("scroll up 99999"), None);
        assert_eq!(step("double-click").map(|s| s.action), Some("double_click".into()));
        assert_eq!(step("click").map(|s| s.action), Some("click".into()));
        assert_eq!(step("type Hello, world!").and_then(|s| s.text), Some("Hello, world!".into()));
    }

    #[test]
    fn chinese_scrolls_pages_and_arrows() {
        for (input, px) in [
            ("向下滚动", 600.0), ("往上滚", -600.0), ("下滑", 600.0), ("请帮我向下滚动一下吧。", 600.0),
            ("向下滚动一点", 200.0), ("往上滚一点点", -200.0), ("向下滾動", 600.0), ("向下捲動", 600.0), ("向下滚动 800", 800.0),
        ] {
            assert_eq!(scrolled(input), Some(px), "{input}");
        }
        assert_eq!(pressed("滚动到底部"), Some("ctrl+end".into()));
        assert_eq!(pressed("回到顶部"), Some("ctrl+home".into()));
        assert_eq!(pressed("到页面最上面"), Some("ctrl+home".into()));
        assert_eq!(pressed("向下翻页"), Some("pagedown".into()));
        assert_eq!(pressed("往上翻一页"), Some("pageup".into()));
        assert_eq!(pressed("按向左键"), Some("left".into()));
        assert_eq!(pressed("按下向右鍵"), Some("right".into()));
        assert_eq!(pressed("按右方向键"), Some("right".into()));
        // "按左键"可能是指鼠标左键，不当成方向键
        assert_eq!(pressed("按左键"), None);
    }

    #[test]
    fn chinese_tabs_navigation_and_text() {
        for (input, chord) in [
            ("新建标签页", "primary+t"), ("打开一个新标签页", "primary+t"), ("下一个标签页", "ctrl+tab"),
            ("切到上一个标签", "ctrl+shift+tab"), ("切换到第三个标签页", "primary+3"), ("第2个标签页", "primary+2"),
            ("最后一个标签页", "primary+9"), ("重新打开刚才关闭的标签页", "primary+shift+t"),
            ("后退", "alt+left"), ("前进", "alt+right"), ("选中地址栏", "primary+l"), ("页面内查找", "primary+f"),
            ("放大", "primary+="), ("缩小页面", "primary+-"), ("恢复默认大小", "primary+0"),
            ("全选", "primary+a"), ("复制选中的内容", "primary+c"), ("把选中的文字加粗", "primary+b"),
            ("斜体", "primary+i"), ("加下划线", "primary+u"), ("光标移到行首", "home"), ("行尾", "end"),
            ("选到行尾", "shift+end"), ("选中前一个词", "ctrl+shift+left"), ("切换程序", "alt+tab"),
            ("按回车", "enter"), ("按 Ctrl 加 A", "ctrl+a"), ("按下 ctrl shift t", "ctrl+shift+t"), ("按Esc键", "escape"),
        ] {
            assert_eq!(pressed(input), Some(chord.into()), "{input}");
        }
        assert_eq!(step("右键").map(|s| s.action), Some("right_click".into()));
        assert_eq!(step("点一下").map(|s| s.action), Some("click".into()));
        assert_eq!(step("输入：明天下午三点开会。").and_then(|s| s.text), Some("明天下午三点开会。".into()));
        assert_eq!(step("输入，你好").and_then(|s| s.text), Some("你好".into()));
    }

    #[test]
    fn chinese_apps() {
        for (input, name) in [
            ("打开计算器", "calculator"), ("打開計算機", "calculator"), ("打开记事本", "notepad"), ("打开浏览器", "browser"),
            ("打开chrome", "chrome"), ("  打開 Chrome。 ", "chrome"), ("开启 Google Chrome!", "chrome"), ("打开谷歌浏览器", "chrome"),
            ("打开下载文件夹", "downloads"), ("打开我的文档", "documents"), ("打开桌面文件夹", "desktop"), ("打开系统设置", "settings"),
            ("启动资源管理器", "files"),
        ] {
            assert_eq!(step(input), Some(open(name)), "{input}");
        }
        // 固定名单以外的在开始菜单里找；只是相近的不直接打开，留给模型判断
        assert_eq!(step("帮我打开百度云盘"), Some(open("百度网盘")));
        assert_eq!(local("打开一下剪映。").unwrap().label, "打开剪映专业版");
        assert_eq!(step("打开微信"), None);
        assert_eq!(step("打开终端"), None);
    }

    #[test]
    fn ordinary_sentences_are_not_commands() {
        for input in [
            "输入框太小了", "向下滚动然后点击发送", "别打开 Chrome", "帮我把发送按钮改成蓝色", "打开设置页面看看",
            "复制一份这个文件", "新建一个文件叫 test.ts", "我想放大这个图标的尺寸", "按照计划执行", "按时提交",
            "后退一步说", "打开我的工作文件夹", "打开桌面", "停止", "发送", "搜索 登录报错", "点击发送按钮",
            "滚动条坏了", "把这一页翻译一下", "", "   ",
        ] {
            assert_eq!(step(input), None, "{input}");
        }
    }

    #[test]
    fn every_command_passes_execution_checks() {
        for input in [
            "向下滚动", "新建标签页", "第3个标签页", "后退", "放大", "恢复缩放", "全选", "复制", "加粗", "行首", "选到行首",
            "按向上键", "按 ctrl 加 shift 加 t", "zoom out", "press pagedown", "scroll to the bottom",
        ] {
            let s = step(input).unwrap_or_else(|| panic!("{input}"));
            if s.action == "press" {
                crate::exec::keys::parse_chord(s.text.as_deref().unwrap()).unwrap_or_else(|e| panic!("{input}: {e}"));
            }
        }
        for (name, ..) in APPS {
            assert!(open_target(name).is_some());
        }
    }

    #[test]
    fn app_names_written_by_a_model() {
        for (id, label, ..) in APPS {
            assert_eq!(app_id(id), Some(*id));
            assert_eq!(app_id(label), Some(*id), "{label}");
        }
        for (name, id) in [
            (" 记事本 ", "notepad"), ("Notepad", "notepad"), ("notepad.exe", "notepad"), ("谷歌浏览器", "chrome"),
            ("Google Chrome", "chrome"), ("Microsoft Edge", "edge"), ("File Explorer", "files"), ("设置", "settings"),
            ("calculator (计算器)", "calculator"), ("settings（系统设置）", "settings"),
        ] {
            assert_eq!(app_id(name), Some(id), "{name}");
        }
        for name in ["", "cmd", "cmd.exe", "powershell", "终端", "微信", "C:\\x\\notepad.exe", "notepad.exe a.txt", "notepad & calc", "桌面", "notepad (cmd)", "notepad (计算器)", "(记事本)"] {
            assert_eq!(app_id(name), None, "{name}");
        }
    }

    #[test]
    fn numbers_labels_and_pointing() {
        assert_eq!(step("显示编号。"), Some(numbers("show")));
        assert_eq!(step("顯示編號"), Some(numbers("show")));
        assert_eq!(step("Show numbers"), Some(numbers("show")));
        assert_eq!(step("隐藏编号"), Some(numbers("hide")));
        for (input, n) in [
            ("点击编号 2", 2), ("點擊編號二", 2), ("点击编号十二", 12), ("点击编号四十八", 48), ("点击编号 49", 0), ("点击编号", 0),
            ("点击编号很多", 0), ("click 2", 2), ("Click number twenty-three", 23), ("click number fifty", 0), ("click forty eight", 48),
        ] {
            assert_eq!(step(input), Some(pick(n)), "{input}");
        }
        // 普通的点击不受影响
        assert_eq!(step("click").map(|s| s.action), Some("click".into()));
        assert_eq!(step("click the button"), None);
        let l = step("标注：看这里").unwrap();
        assert_eq!((l.action.as_str(), l.text.as_deref(), l.x, l.y), ("label", Some("看这里"), Some(500.0), Some(400.0)));
        assert_eq!(step("label Hello").and_then(|s| s.text), Some("Hello".into()));
        assert_eq!(step("标注一下").map(|s| s.action), None);
        assert_eq!(step("指出静音按钮").map(|s| s.action), Some("point".into()));
        assert_eq!(step("Point to the Search button.").map(|s| s.action), Some("point".into()));
        assert_eq!(step("指出静音按钮然后点击"), None);
        assert_eq!(local("点击编号三").unwrap().label, "点击编号 3");
    }

    #[test]
    fn labels_are_readable() {
        assert_eq!(local("向下滚动一点").unwrap().label, "向下滚动一点");
        assert_eq!(local("往上滚").unwrap().label, "向上滚动");
        assert_eq!(local("第三个标签页").unwrap().label, "切到第 3 个标签页");
        assert_eq!(local("按 Ctrl 加 Shift 加 S").unwrap().label, "按 Ctrl+Shift+S");
        assert_eq!(local("打开下载文件夹").unwrap().label, "打开下载文件夹");
        assert_eq!(local("新建标签页").unwrap().label, "新建标签页");
    }

    #[test]
    fn a_little_more_follows_only_a_recent_scroll() {
        let t0 = Instant::now();
        reset();
        assert_eq!(matches_at("再滚动一点", t0), None);
        completed_at(&scroll(-600.0), t0);
        let c = matches_at("再滚动一点", t0 + Duration::from_secs(3)).unwrap();
        assert_eq!(c.step.dy.map(|d| (d * WHEEL).round()), Some(-200.0));
        // 用过一次就作废，要再滚一次才能接着说
        assert_eq!(matches_at("再滚动一点", t0 + Duration::from_secs(4)), None);
        completed_at(&scroll(600.0), t0);
        assert_eq!(matches_at("继续滚动", t0 + Duration::from_secs(1)).unwrap().step.dy.map(|d| (d * WHEEL).round()), Some(600.0));
        completed_at(&scroll(600.0), t0);
        assert_eq!(matches_at("再往上一点", t0 + Duration::from_secs(1)).unwrap().step.dy.map(|d| (d * WHEEL).round()), Some(-200.0));
        completed_at(&scroll(600.0), t0);
        assert_eq!(matches_at("a bit more", t0 + Duration::from_secs(16)), None);
        // 中间有别的指令也作废
        completed_at(&scroll(600.0), t0);
        assert!(matches_at("新建标签页", t0).is_some());
        assert_eq!(matches_at("再滚动一点", t0), None);
    }
}
