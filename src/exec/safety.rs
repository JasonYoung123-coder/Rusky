//! 安全规则：控件名过滤、动作风险分级、哪些动作必须确认、同一动作不准重复。
//! 原则（与 Opensky 一致）：判断只依据本机事实（控件自己的名字、前台程序、按键）。
//! 模型声明一个动作"会付款/会发送"只会多问一次，永远不能少问一次。
//! 移植自 Opensky 的 app/controls/cost.js、map.js、guard.js（MIT，Copyright (c) 2026 Saad Kamal and Opensky contributors）。

use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// 模型提议的一步动作
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// click / double_click / right_click / type / press / scroll / open / record / copy_region / label ...
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub x: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub y: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dy: Option<f64>,
    /// 框和线的大小（0–1000）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// 拖动经过的点（0–1000），第一个点按下、最后一个点松开。写成 {x,y} 或 [x,y] 都行
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "points")]
    pub path: Option<Vec<[f64; 2]>>,
    /// 拖动时用平滑曲线穿过这些点
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<bool>,
    /// 模型自己声明的后果：none / pay / delete / run / send / move / agree
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect: Option<String>,
}

fn points<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Vec<[f64; 2]>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum P {
        Pair([f64; 2]),
        Named { x: f64, y: f64 },
    }
    let list = Option::<Vec<P>>::deserialize(d)?;
    Ok(list.map(|l| l.into_iter().map(|p| match p { P::Pair(p) => p, P::Named { x, y } => [x, y] }).collect()))
}

impl Step {
    pub fn is_click(&self) -> bool {
        self.action.contains("click")
    }
    /// 鼠标键会落在画面上某个位置的动作。拖动的 x、y 是起点
    pub fn aims(&self) -> bool {
        self.is_click() || self.drags()
    }
    /// 按住左键移动的动作：拖动，或照一幅图逐笔画
    pub fn drags(&self) -> bool {
        matches!(self.action.as_str(), "drag" | "sketch")
    }
    fn text(&self) -> &str {
        self.text.as_deref().unwrap_or("")
    }
}

/// 前台程序：id 是 Windows 上的可执行文件名（如 chrome.exe）
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct App {
    pub id: String,
    pub name: String,
}

// ---------------- 控件名过滤 ----------------

static CONTROL_CHARS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Cc}\p{Cf}]").unwrap());
static TOKEN_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?-u:\b)(?:sk-|gh[pousr]_|xox[baprs]-|bearer(?-u:\b)|otp(?-u:\b))").unwrap());
static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?:@|://|www\.|(?-u:\b)(?:password|passcode|secret|token|api[ _-]?key|verification code)(?-u:\b)|[A-Za-z0-9_-]{26}|(?:[0-9][ -]?){6})").unwrap()
});

/// 控件名会交给模型，所以去掉任何可能是隐私的：邮箱、网址、令牌、密码字样、长串数字、控制字符、超长名字。
/// 不合格返回空字符串。
pub fn clean_name(name: &str) -> String {
    if name.encode_utf16().count() > 96 || CONTROL_CHARS.is_match(name) || TOKEN_PREFIX.is_match(name) || PRIVATE.is_match(name) {
        return String::new();
    }
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

// ---------------- 风险分级 ----------------

const DECLARED: [&str; 6] = ["pay", "delete", "run", "send", "move", "agree"];
/// 先匹配到的优先：问的是最贵的那种读法
const ORDER: [&str; 7] = ["pay", "delete", "run", "send", "record", "move", "agree"];

const LATIN: &[(&str, &[&str])] = &[
    ("pay", &[
        "pay(?:ment)?", "buy", "purchase", "check ?out", "subscribe", "donate", "transfer", "withdraw", "bid",
        "book(?: (?:now|it|this|room|flight|ticket|table).*)?", "reserve", "order(?: now)?$",
        "(?:place|complete|submit|confirm) (?:your |my |the )?(?:order|booking|payment|purchase)",
        "pagar", "comprar", "payer", "acheter", "commander", "bezahlen", "kaufen", "kostenpflichtig", "paga", "acquista",
        "betalen", "kopen", "оплатить", "купить", "zapłać", "kup",
    ]),
    ("delete", &[
        "delete", "remove", "erase", "trash", "discard", "uninstall", "wipe", "destroy", "don[’']?t save",
        "clear (?:all|history|data)", "empty (?:trash|bin|recycle bin)", "(?:close|deactivate) account",
        "reset (?:all|everything|settings|device|this pc)", "format (?:disk|drive|card)",
        "eliminar", "borrar", "supprimer", "effacer", "löschen", "entfernen", "excluir", "apagar", "elimina", "verwijderen",
        "удалить", "usuń",
    ]),
    ("send", &[
        "send", "post", "publish", "share", "submit", "tweet", "invite", "enviar", "publicar", "compartir", "compartilhar",
        "envoyer", "publier", "partager", "senden", "veröffentlichen", "teilen", "invia", "pubblica", "condividi",
        "verzenden", "delen", "отправить", "опубликовать", "wyślij",
    ]),
    ("move", &["move", "rename", "new folder with selection", "replace"]),
    ("agree", &[
        "allow", "authori[sz]e", "approve", "grant", "install", "sign(?: (?:now|here|document))?$", "deploy", "merge", "i agree",
    ]),
];

/// 不用空格分词的文字（中日韩等）在名字的任何位置都算
const UNSPACED: &[(&str, &str)] = &[
    ("pay", "支付|付款|购买|購買|下单|下單|订购|訂購|結帳|结账|結賬|購入|注文|支払|予約する|결제|구매|주문|지불|ادفع|شراء|دفع|भुगतान|खरीद"),
    ("delete", "删除|刪除|移除|清空|卸载|解除安裝|削除|消去|ゴミ箱|삭제|제거|비우기|حذف|हटाएं|मिटाएं"),
    ("send", "发送|發送|傳送|发布|發佈|發布|分享|提交|送信|投稿|共有|公開|보내기|전송|게시|공유|제출|إرسال|نشر|مشاركة|भेजें|साझा"),
    ("move", "移动|移動|重命名|重新命名|名前を変更|이동|이름 변경"),
    ("agree", "授权|授權|允许|允許|批准|安装|安裝|許可|承認|インストール|허용|승인|설치"),
];

static PATTERNS: LazyLock<Vec<(&'static str, Regex, Option<Regex>)>> = LazyLock::new(|| {
    LATIN
        .iter()
        .map(|(kind, words)| {
            // 拉丁文字要求词边界，"Bookmarks" 不算 "Book"
            let latin = Regex::new(&format!(r"(?i)(?:^|[^\p{{L}}\p{{N}}])(?:{})(?:$|[^\p{{L}}\p{{N}}])", words.join("|"))).unwrap();
            let unspaced = UNSPACED.iter().find(|(k, _)| k == kind).map(|(_, p)| Regex::new(p).unwrap());
            (*kind, latin, unspaced)
        })
        .collect()
});
/// 看起来贵、其实只是打开一个页面或给列表排序
static HARMLESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:orders|order (?:by|history)|posts$|bookings$|payments?$|shared|move (?:up|down))").unwrap());

/// 按钮名字意味着什么后果
pub fn named(name: Option<&str>) -> Option<&'static str> {
    let name = name.filter(|n| !n.is_empty())?;
    if HARMLESS.is_match(name) {
        return None;
    }
    PATTERNS
        .iter()
        .find(|(_, latin, unspaced)| latin.is_match(name) || unspaced.as_ref().is_some_and(|u| u.is_match(name)))
        .map(|(kind, ..)| *kind)
}

static TERMINALS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)terminal|iterm|warp|ghostty|kitty|alacritty|wezterm|hyper|tabby|rio\b|^(?:cmd|powershell|pwsh|conhost|wsl|bash|putty|mintty|openconsole)(?:\.exe)?$|vscode|^code(?: - insiders)?(?:\.exe)?$|cursor|todesktop|windsurf|vscodium|zed|jetbrains|idea64|pycharm|webstorm").unwrap()
});
static MESSENGERS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)mobilesms|whatsapp|telegram|signal|slack|discord|teams|messenger|wechat|xinwechat|line\b|kakao|viber|skype|zoom|lark|feishu|dingtalk|qq\.exe|^weixin(?:\.exe)?$").unwrap()
});
static MAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)apple\.mail|outlook|thunderbird|spark|airmail|olk(?:\.exe)?$|foxmail").unwrap());
static FILES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)apple\.finder|^explorer(?:\.exe)?$").unwrap());
static EDITING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:shift\+)?(?:tab|escape|left|right|up|down|home|end|pageup|pagedown|backspace|[a-z0-9,./=\[\]-])$").unwrap()
});
static COMMANDS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:primary|ctrl|alt|shift)(?:\+(?:primary|ctrl|alt|shift))?\+(?:tab|left|right|up|down|home|end|pageup|pagedown|[a-z0-9,./=\[\]-])$").unwrap()
});
static PASTE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:primary|ctrl)\+(?:shift\+)?v$").unwrap());

/// 回车和空格会按下当前焦点，所以要知道焦点在哪个程序
fn submits(step: &Step, app: Option<&App>) -> Option<&'static str> {
    let Some(app) = app else { return Some("unknown") };
    if TERMINALS.is_match(&app.id) {
        return Some("run");
    }
    if MESSENGERS.is_match(&app.id) {
        return Some("send");
    }
    if step.effect.as_deref() == Some("none") { None } else { Some("unknown") }
}

fn key(step: &Step, app: Option<&App>, mac: bool) -> Option<&'static str> {
    let chord = step.text().to_lowercase();
    if chord == "enter" || chord == "space" {
        return submits(step, app);
    }
    if chord == "shift+enter" {
        return None;
    }
    if chord.ends_with("+enter") {
        return Some("send");
    }
    if chord == "delete" || chord == "backspace" || chord.ends_with("+delete") || chord.ends_with("+backspace") {
        if chord == "backspace" {
            return None;
        }
        if chord == "delete" && (mac || app.is_some_and(|a| !FILES.is_match(&a.id))) {
            return None;
        }
        return Some("delete");
    }
    if app.is_some_and(|a| MAIL.is_match(&a.id)) && chord == "primary+shift+d" {
        return Some("send");
    }
    if chord == "primary+alt+v" {
        return Some("move");
    }
    // 粘贴进终端，粘贴内容里的换行会执行命令
    if app.is_none_or(|a| TERMINALS.is_match(&a.id)) && PASTE.is_match(&chord) {
        return Some(if app.is_some() { "run" } else { "unknown" });
    }
    if EDITING.is_match(&chord) || COMMANDS.is_match(&chord) { None } else { Some("unknown") }
}

/// 在桌面和文件夹窗口里拖动就是移动文件，不管模型怎么说
pub fn moves_files(app_id: &str) -> bool {
    FILES.is_match(app_id)
}

/// 这一步做错了会付出什么代价：pay / delete / run / send / record / move / agree / unknown，没有代价返回 None。
/// `item_name` 是点击目标控件的名字（来自本机 UIA）；`mac` 只给移植过来的测试用。
pub fn cost_on(step: &Step, item_name: Option<&str>, has_item: bool, app: Option<&App>, mac: bool) -> Option<&'static str> {
    let mut found: Vec<&'static str> = Vec::new();
    if step.action == "record" {
        found.push("record");
    }
    if let Some(e) = step.effect.as_deref() {
        if let Some(d) = DECLARED.iter().find(|d| **d == e) {
            found.push(d);
        }
    }
    if matches!(step.action.as_str(), "click" | "double_click" | "drag" | "sketch") {
        if let Some(kind) = named(item_name) {
            found.push(kind);
        } else if !has_item && step.effect.as_deref() != Some("none") {
            // 本机和请求里都说不清这一下会点到什么
            found.push("unknown");
        }
    }
    if step.action == "press" {
        if let Some(k) = key(step, app, mac) {
            found.push(k);
        }
    }
    if step.action == "type" && (step.text().contains('\n') || step.text().contains('\r')) {
        if let Some(k) = submits(step, app) {
            found.push(k);
        }
    }
    ORDER.iter().find(|k| found.contains(k)).copied().or(found.contains(&"unknown").then_some("unknown"))
}

pub fn cost(step: &Step, item_name: Option<&str>, app: Option<&App>) -> Option<&'static str> {
    cost_on(step, item_name, item_name.is_some(), app, false)
}

/// 付款、删除、执行命令，以及说不出名字的点击，需要人亲手确认（视频里的声音说"允许"不能代替）
pub fn needs_hand(step: &Step, kind: Option<&str>, has_item: bool) -> bool {
    matches!(kind, Some("pay" | "delete" | "run" | "unknown")) || (step.aims() && !has_item)
}

static SAFE_KEY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:tab|shift\+tab|escape|left|right|up|down|home|end|pageup|pagedown|primary\+[lfta=\-1-9]|ctrl\+(?:shift\+)?tab)$").unwrap()
});

/// 需要先给人看一眼的动作。控件名字来自目标程序，不能证明意图，所以点击一律要看。
pub fn needs_review(step: &Step) -> bool {
    if step.aims() {
        return true;
    }
    if step.action == "press" {
        return !SAFE_KEY.is_match(step.text());
    }
    // 固定名单里的程序都是系统自带或浏览器，开始菜单里的什么都有
    if step.action == "open" {
        return super::commands::open_target(step.text()).is_none();
    }
    matches!(step.action.as_str(), "record" | "copy_region" | "type")
}

/// 会改变屏幕状态的动作
pub fn mutates(step: &Step) -> bool {
    step.aims() || matches!(step.action.as_str(), "type" | "press" | "scroll" | "open")
}

/// 动作的"签名"，用来判断是不是在重复上一次没有效果的动作
#[derive(Debug, Clone, PartialEq)]
pub enum Signature {
    Point { action: String, x: f64, y: f64 },
    Key(String),
}

/// `target` 是点中控件的 (窗口令牌, 控件令牌)
pub fn signature(step: &Step, target: Option<(&str, &str)>) -> Signature {
    if step.is_click() {
        return match (target, step.x, step.y) {
            (Some((w, c)), ..) => Signature::Key(serde_json::json!([step.action, w, c]).to_string()),
            (None, Some(x), Some(y)) if x.is_finite() && y.is_finite() => Signature::Point { action: step.action.clone(), x, y },
            _ => Signature::Key(serde_json::json!([step.action]).to_string()),
        };
    }
    if step.drags() {
        return Signature::Key(serde_json::json!([step.action, step.path, step.text]).to_string());
    }
    if step.action == "scroll" {
        return Signature::Key(serde_json::json!([step.action, step.dy]).to_string());
    }
    Signature::Key(serde_json::json!([step.action, step.text]).to_string())
}

/// 坐标点击挪了不到 5 像素也算重复
pub fn repeats(attempt: &Signature, retry: Option<&Signature>) -> bool {
    match (attempt, retry) {
        (_, None) => false,
        (Signature::Point { action: a, x: ax, y: ay }, Some(Signature::Point { action: b, x: bx, y: by })) => {
            a == b && (ax - bx).abs() < 5.0 && (ay - by).abs() < 5.0
        }
        (a, Some(b)) => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn click(effect: Option<&str>) -> Step {
        Step { action: "click".into(), x: Some(5.0), y: Some(5.0), effect: effect.map(Into::into), ..Default::default() }
    }
    fn press(text: &str, effect: Option<&str>) -> Step {
        Step { action: "press".into(), text: Some(text.into()), effect: effect.map(Into::into), ..Default::default() }
    }
    fn typed(text: &str) -> Step {
        Step { action: "type".into(), text: Some(text.into()), effect: Some("none".into()), ..Default::default() }
    }
    fn app(id: &str) -> App {
        App { id: id.into(), name: id.into() }
    }

    #[test]
    fn private_names_never_reach_the_model() {
        for s in [
            "user@test.org", "secret", "sk-private", "Bearer abc", "otp code", "a\nDelete", "123 456 789",
            "https://example.org", "\u{202E}txt", &"x".repeat(97), "ghp_abcdef", "API key", "Verification code",
            "abcdefghijklmnopqrstuvwxyz",
        ] {
            assert_eq!(clean_name(s), "", "{s:?}");
        }
        assert_eq!(clean_name("  검색  "), "검색");
        assert_eq!(clean_name("搜索  文件"), "搜索 文件");
        assert_eq!(clean_name("Tokens"), "Tokens");
        assert_eq!(clean_name("12345"), "12345");
    }

    #[test]
    fn buttons_that_pay_send_or_delete_ask_whatever_the_model_says() {
        for (name, kind) in [
            ("Pay $95.00", "pay"), ("Book now", "pay"), ("Place your order", "pay"), ("Subscribe", "pay"),
            ("Move to Trash", "delete"), ("Don’t Save", "delete"), ("Send", "send"), ("Post", "send"), ("Rename", "move"),
            ("Allow", "agree"), ("付款", "pay"), ("삭제", "delete"), ("Löschen", "delete"), ("Enviar", "send"), ("送信", "send"),
            ("确认删除", "delete"), ("立即购买", "pay"), ("发送", "send"),
        ] {
            assert_eq!(cost(&click(Some("none")), Some(name), None), Some(kind), "{name}");
        }
    }

    #[test]
    fn ordinary_clicks_and_typing_do_not_ask() {
        let browser = app("chrome.exe");
        for name in ["Search", "Next", "Bookmarks", "Order history", "Posts", "Reply", "Format", "Settings", "Close", "搜索"] {
            assert_eq!(cost(&click(None), Some(name), None), None, "{name}");
        }
        assert_eq!(cost(&click(Some("none")), None, None), None);
        for step in [
            Step { action: "type".into(), text: Some("Buy in bulk".into()), ..Default::default() },
            Step { action: "right_click".into(), x: Some(5.0), y: Some(5.0), ..Default::default() },
            Step { action: "copy_region".into(), ..Default::default() },
            press("primary+c", None), press("primary+shift+t", None), press("backspace", None), press("shift+enter", None),
            press("enter", Some("none")),
        ] {
            assert_eq!(cost(&step, None, Some(&browser)), None, "{step:?}");
        }
    }

    #[test]
    fn dragging_is_treated_like_clicking() {
        let drag = |effect: Option<&str>| Step { action: "drag".into(), x: Some(5.0), y: Some(5.0), path: Some(vec![[5.0, 5.0], [9.0, 9.0]]), effect: effect.map(Into::into), ..Default::default() };
        assert!(needs_review(&drag(None)) && mutates(&drag(None)) && !drag(None).is_click());
        assert_eq!(cost(&drag(Some("none")), None, None), None);
        assert_eq!(cost(&drag(None), None, None), Some("unknown"));
        assert_eq!(cost(&drag(Some("move")), None, None), Some("move"));
        assert!(needs_hand(&drag(None), None, false));
        assert!(moves_files("explorer.exe") && !moves_files("mspaint.exe"));
        let other = Step { path: Some(vec![[5.0, 5.0], [9.0, 10.0]]), ..drag(None) };
        assert!(!repeats(&signature(&drag(None), None), Some(&signature(&other, None))));
        assert!(repeats(&signature(&drag(None), None), Some(&signature(&drag(None), None))));
    }

    #[test]
    fn a_model_can_add_a_question_but_never_remove_one() {
        assert_eq!(cost(&click(Some("pay")), Some("Continue"), None), Some("pay"));
        assert_eq!(cost(&click(Some("none")), Some("Delete"), None), Some("delete"));
        assert_eq!(cost(&click(Some("send")), Some("Pay now"), None), Some("pay"));
        assert_eq!(cost(&click(Some("made up")), Some("Continue"), None), None);
    }

    #[test]
    fn anything_that_cannot_be_placed_asks_first() {
        let browser = app("chrome.exe");
        assert_eq!(cost(&click(None), None, None), Some("unknown"));
        assert_eq!(cost(&press("enter", None), None, Some(&browser)), Some("unknown"));
        assert_eq!(cost(&press("enter", Some("none")), None, None), Some("unknown"));
        assert_eq!(cost(&press("primary+alt+shift+enter", None), None, None), Some("send"));
        assert_eq!(cost(&press("meta+x", None), None, Some(&browser)), Some("unknown"));
    }

    #[test]
    fn return_runs_commands_in_a_terminal_and_sends_in_a_chat() {
        for id in ["WindowsTerminal.exe", "powershell.exe", "cmd.exe", "Code.exe", "Cursor.exe", "pwsh.exe"] {
            let a = app(id);
            assert_eq!(cost(&press("enter", Some("none")), None, Some(&a)), Some("run"), "{id}");
            assert_eq!(cost(&typed("ls\n"), None, Some(&a)), Some("run"), "{id}");
            assert_eq!(cost(&press("primary+v", Some("none")), None, Some(&a)), Some("run"), "{id}");
        }
        for id in ["Slack.exe", "WeChat.exe", "Weixin.exe", "Feishu.exe", "DingTalk.exe", "QQ.exe"] {
            let a = app(id);
            assert_eq!(cost(&press("enter", Some("none")), None, Some(&a)), Some("send"), "{id}");
            assert_eq!(cost(&typed("hi\n"), None, Some(&a)), Some("send"), "{id}");
        }
    }

    #[test]
    fn keys_that_delete_files_ask() {
        let explorer = app("explorer.exe");
        let browser = app("chrome.exe");
        assert_eq!(cost(&press("primary+backspace", None), None, Some(&browser)), Some("delete"));
        assert_eq!(cost(&press("shift+delete", None), None, Some(&explorer)), Some("delete"));
        assert_eq!(cost_on(&press("delete", None), None, false, Some(&explorer), false), Some("delete"));
        assert_eq!(cost_on(&press("delete", None), None, false, None, false), Some("delete"));
        assert_eq!(cost_on(&press("delete", None), None, false, Some(&browser), false), None);
        assert_eq!(cost_on(&press("delete", None), None, false, Some(&browser), true), None);
    }

    #[test]
    fn paying_deleting_commands_and_unreadable_buttons_need_a_hand() {
        for kind in ["pay", "delete", "run", "unknown"] {
            assert!(needs_hand(&click(None), Some(kind), true));
        }
        assert!(needs_hand(&click(Some("none")), None, false));
        for kind in [Some("send"), Some("move"), Some("agree"), None] {
            assert!(!needs_hand(&click(None), kind, true));
        }
        assert!(!needs_hand(&Step { action: "record".into(), ..Default::default() }, Some("record"), false));
    }

    #[test]
    fn review_and_mutation_rules() {
        assert!(needs_review(&click(None)));
        assert!(!needs_review(&press("tab", None)));
        assert!(!needs_review(&press("primary+t", None)));
        assert!(needs_review(&press("enter", None)));
        assert!(needs_review(&typed("x")));
        assert!(!needs_review(&Step { action: "scroll".into(), dy: Some(3.0), ..Default::default() }));
        assert!(mutates(&Step { action: "scroll".into(), ..Default::default() }));
        assert!(!mutates(&Step { action: "copy_region".into(), ..Default::default() }));
    }

    #[test]
    fn retries_compare_targets_and_nearby_points() {
        let a = signature(&click(None), None);
        let near = signature(&Step { x: Some(9.0), y: Some(1.0), ..click(None) }, None);
        let far = signature(&Step { x: Some(10.0), ..click(None) }, None);
        assert!(repeats(&a, Some(&near)));
        assert!(!repeats(&a, Some(&far)));
        assert!(!repeats(&a, None));
        let pressed = signature(&click(None), Some(("w", "c")));
        let moved = signature(&Step { x: Some(400.0), ..click(None) }, Some(("w", "c")));
        assert!(repeats(&pressed, Some(&moved)), "同一个控件，换个坐标也算重复");
        assert!(!repeats(&pressed, Some(&signature(&click(None), Some(("w", "other"))))));
        assert!(repeats(&signature(&press("enter", None), None), Some(&signature(&press("enter", None), None))));
    }
}
