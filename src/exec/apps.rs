//! 开始菜单里的程序：按名字找，再交给系统打开。
//!
//! - 只认系统登记在开始菜单里的（桌面程序、商店应用、Steam 游戏），不接受路径和命令行，也不搜可执行文件
//! - 命令行、脚本解释器、注册表和系统管理工具、卸载程序不在内：打开它们等于让模型有机会执行命令
//! - 名字对得准就直接用；只是相近时把那几个名字交给模型去选，其余的程序名不出本机

use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;

#[derive(Debug, Clone, PartialEq)]
pub struct App {
    /// 开始菜单里显示的名字
    pub name: String,
    /// 在 shell:AppsFolder 里的编号，打开时用
    pub id: String,
    /// 桌面程序的可执行文件名（小写），用来认出它的窗口；商店应用没有
    pub exe: Option<String>,
}

/// 命令行、注册表、卸载程序的名字
static OFF_LIMITS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)卸载|命令提示符|注册表|^终端$|uninstall|\b(?:command prompt|cmd|power ?shell|shell|bash|terminal|console|regedit|registry)\b").unwrap()
});

/// 能不能让语音和模型打开。`target` 是快捷方式指向的文件，商店应用没有
fn allowed(name: &str, id: &str, target: Option<&str>) -> bool {
    static EXE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:cmd|power\w*shell.*|pwsh.*|wt|\w*terminal|conhost|openconsole|\w*bash|git-(?:cmd|bash)|mintty|wsl\w*|pythonw?[\d.]*|pyw?|ipython|node|deno|bun|ruby\w*|perl\w*|php|java|",
            r"wscript|cscript|mshta|msiexec|regedit|regedt32|reg|mmc|rundll32|regsvr32|hh|psql|sqlcmd|mysql|msconfig|schtasks|diskpart|runas|control|",
            r"putty|kitty|xshell|securecrt|mobaxterm\w*|tabby|alacritty|wezterm\w*|warp|hyper|conemu\w*|cmder|unins.*|.*uninst.*|.*卸载.*)$"
        ))
        .unwrap()
    });
    static PACKAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)terminal|powershell|python|ubuntu|debian|kali|suse|linux|fedora|oracle").unwrap());
    static GAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^steam://rungameid/\d+$").unwrap());
    if name.trim().is_empty() || OFF_LIMITS.is_match(name) {
        return false;
    }
    match target.filter(|t| !t.is_empty()) {
        Some(t) if GAME.is_match(t) => true,
        Some(t) => file_name(t).strip_suffix(".exe").is_some_and(|stem| !EXE.is_match(stem)),
        // 商店应用的编号是"包名!入口"；别的都说不清指向什么，不打开
        None => GAME.is_match(id) || (id.contains('!') && !id.contains(['\\', '/', ':']) && !PACKAGE.is_match(id)),
    }
}

fn file_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase()
}

/// 比较用的写法：去掉大小写、空格和标点，再去掉"应用""软件"这类后缀
fn plain(name: &str) -> String {
    let t: String = name.trim().to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect();
    for tail in ["应用程序", "客户端", "电脑版", "应用", "软件", "程序"] {
        if let Some(head) = t.strip_suffix(tail).filter(|h| h.chars().count() >= 2) {
            return head.to_string();
        }
    }
    t
}

/// 大家常叫、但和开始菜单里的名字对不上的说法（都是 `plain` 之后的写法）
const ALIASES: &[(&str, &str)] = &[
    ("百度云盘", "百度网盘"), ("百度云", "百度网盘"), ("baidunetdisk", "百度网盘"),
    ("paint", "画图"), ("mspaint", "画图"), ("画图板", "画图"), ("wechat", "微信"), ("weixin", "微信"), ("dingtalk", "钉钉"), ("feishu", "飞书"), ("lark", "飞书"),
    ("vscode", "visualstudiocode"), ("网易云", "网易云音乐"), ("ps", "adobephotoshop"),
];

fn distance(a: &[char], b: &[char]) -> usize {
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.iter().enumerate() {
        let mut corner = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let next = (corner + usize::from(x != y)).min(row[j] + 1).min(row[j + 1] + 1);
            corner = row[j + 1];
            row[j + 1] = next;
        }
    }
    row[b.len()]
}

/// 两个名字有多像，0–1。一个包含另一个时至少算 0.5
fn likeness(a: &str, b: &str) -> f64 {
    let (x, y): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let long = x.len().max(y.len());
    if long == 0 {
        return 0.0;
    }
    let same = 1.0 - distance(&x, &y) as f64 / long as f64;
    if x.len().min(y.len()) >= 2 && (a.contains(b) || b.contains(a)) { same.max(0.5 + same / 2.0) } else { same }
}

impl App {
    /// 这是不是它的窗口：可执行文件对得上，或标题就是（"…… - "后面是）它的名字
    pub fn owns(&self, title: &str, exe: &str) -> bool {
        self.exe.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(exe)) || title == self.name || title.ends_with(&format!(" - {}", self.name))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    One(App),
    /// 没有对得准的，这几个名字相近
    Close(Vec<String>),
    None,
}

const CLOSE: usize = 5;

fn search(apps: &[App], asked: &str) -> Found {
    let q = plain(asked);
    let n = q.chars().count();
    if n == 0 || n > 60 || asked.contains(['\\', '/', ':', '&', '|']) || OFF_LIMITS.is_match(asked.trim()) {
        return Found::None;
    }
    let exact = |q: &str| apps.iter().find(|a| plain(&a.name) == q).cloned();
    let known = ALIASES.iter().find(|a| a.0 == q).map(|a| a.1);
    if let Some(a) = exact(&q).or_else(|| known.and_then(exact)) {
        return Found::One(a);
    }
    let q = known.unwrap_or(&q);
    let n = q.chars().count();
    // 只说了名字的前一段（"剪映" → 剪映专业版），或英文名中间的一个词（photoshop）；占的比例太小就可能是另一个程序
    let part: Vec<&App> = apps
        .iter()
        .filter(|a| {
            let name = plain(&a.name);
            let word = q.is_ascii() && n >= 4 && name.contains(q);
            let first = a.name.to_lowercase().split_whitespace().next() == Some(q);
            n >= 2 && (first || (name.starts_with(q) || word) && n * 5 >= name.chars().count() * 2)
        })
        .collect();
    if let [a] = part[..] {
        return Found::One(a.clone());
    }
    let mut near: Vec<(f64, &str)> = apps.iter().map(|a| (likeness(q, &plain(&a.name)), a.name.as_str())).filter(|s| s.0 >= 0.5).collect();
    near.sort_by(|a, b| b.0.total_cmp(&a.0));
    near.dedup_by(|a, b| a.1 == b.1);
    if near.is_empty() { Found::None } else { Found::Close(near.iter().take(CLOSE).map(|s| s.1.to_string()).collect()) }
}

/// 刚装的程序要能找到：没找到而名单又不新时重读一次
const FRESH: Duration = Duration::from_secs(5);
const KEEP: Duration = Duration::from_secs(600);
type Cache = Option<(Instant, Arc<Vec<App>>)>;
static LIST: Mutex<Cache> = Mutex::new(None);

fn list(max_age: Duration) -> Arc<Vec<App>> {
    let mut slot = LIST.lock().unwrap();
    if let Some((_, apps)) = slot.as_ref().filter(|(at, _)| at.elapsed() < max_age) {
        return apps.clone();
    }
    let apps = Arc::new(load());
    *slot = Some((Instant::now(), apps.clone()));
    apps
}

/// 先读好名单，第一次说"打开……"时不用等
pub fn warm() {
    std::thread::spawn(|| list(KEEP));
}

pub fn find(asked: &str) -> Found {
    match search(&list(KEEP), asked) {
        Found::One(a) => Found::One(a),
        _ => search(&list(FRESH), asked),
    }
}

/// 名字完全一致的那个（步骤里的名字已经由 `find` 换成了开始菜单里的写法）
pub fn get(name: &str) -> Option<App> {
    list(KEEP).iter().find(|a| a.name == name).cloned()
}

/// 打不开的原因，给模型看，也可能显示给人
pub fn why_not(asked: &str) -> String {
    match find(asked) {
        Found::Close(names) => format!("开始菜单里没有叫“{asked}”的程序，名字相近的有：{}。能确定是哪个就用它的全名重试，不能确定就问用户", names.join("、")),
        _ => format!("不能打开 {asked}：开始菜单里没有找到，或者它是命令行、系统管理、卸载这类不允许打开的程序。知道它的正式名称就换一个重试，否则告诉用户"),
    }
}

#[cfg(all(windows, not(test)))]
fn load() -> Vec<App> {
    shell::on_shell_thread(shell::read).unwrap_or_default()
}

#[cfg(not(any(windows, test)))]
fn load() -> Vec<App> {
    Vec::new()
}

/// 测试不看这台电脑装了什么
#[cfg(test)]
fn load() -> Vec<App> {
    ["画图", "百度网盘", "阿里云盘", "夸克网盘", "企业微信", "剪映专业版", "Adobe Photoshop 2024", "Visual Studio Code", "WPS Office", "WPS 图片", "QQ", "QQ音乐"]
        .into_iter()
        .map(|n| App { name: n.into(), id: format!("test.{n}"), exe: None })
        .collect()
}

#[cfg(windows)]
pub use shell::launch;

#[cfg(windows)]
#[cfg_attr(test, allow(dead_code))]
mod shell {
    use super::{allowed, file_name, App};
    use anyhow::{anyhow, Result};
    use windows::core::{GUID, HSTRING, PWSTR};
    use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
    use windows::Win32::UI::Shell::Common::ITEMIDLIST;
    use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
    use windows::Win32::UI::Shell::{
        BHID_EnumItems, FOLDERID_AppsFolder, IEnumShellItems, IShellItem, IShellItem2, SHCreateItemInKnownFolder, SHGetIDListFromObject, SHGetKnownFolderItem,
        ShellExecuteExW, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI, SEE_MASK_IDLIST, SHELLEXECUTEINFOW, SIGDN, SIGDN_NORMALDISPLAY, SIGDN_PARENTRELATIVEPARSING,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::Interface;

    /// System.Link.TargetParsingPath
    const TARGET: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xb9b4b3fc_2b51_4a42_b5d8_324146afcf25), pid: 2 };

    /// 外壳对象要单线程套间，另开一个线程用完就关
    pub fn on_shell_thread<T: Send + 'static>(f: fn() -> Result<T>) -> Option<T> {
        run(f).and_then(|r| r.ok())
    }

    fn run<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        std::thread::spawn(move || unsafe {
            let ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
            let r = f();
            if ready {
                CoUninitialize();
            }
            r
        })
        .join()
        .ok()
    }

    unsafe fn take(p: windows::core::Result<PWSTR>) -> Option<String> {
        let p = p.ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const _));
        s.filter(|s| !s.is_empty())
    }

    pub fn read() -> Result<Vec<App>> {
        unsafe {
            let folder: IShellItem = SHGetKnownFolderItem(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, None)?;
            let items: IEnumShellItems = folder.BindToHandler(None, &BHID_EnumItems)?;
            let mut apps = Vec::new();
            loop {
                let mut one = [None];
                let mut got = 0;
                if items.Next(&mut one, Some(&mut got)).is_err() || got == 0 {
                    return Ok(apps);
                }
                let Some(item) = one[0].take() else { return Ok(apps) };
                let text = |kind: SIGDN| take(item.GetDisplayName(kind));
                let (Some(name), Some(id)) = (text(SIGDN_NORMALDISPLAY), text(SIGDN_PARENTRELATIVEPARSING)) else { continue };
                let target = item.cast::<IShellItem2>().ok().and_then(|i| take(i.GetString(&TARGET)));
                if allowed(&name, &id, target.as_deref()) {
                    apps.push(App { name, id, exe: target.map(|t| file_name(&t)).filter(|f| f.ends_with(".exe")) });
                }
            }
        }
    }

    /// 和在开始菜单里点它一样
    pub fn launch(app: &App) -> Result<()> {
        let (id, name) = (app.id.clone(), app.name.clone());
        run(move || unsafe {
            let item: IShellItem = SHCreateItemInKnownFolder(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT, &HSTRING::from(id))?;
            let list: *mut ITEMIDLIST = SHGetIDListFromObject(&item)?;
            let mut info = SHELLEXECUTEINFOW {
                cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                fMask: SEE_MASK_IDLIST | SEE_MASK_FLAG_NO_UI,
                lpIDList: list as *mut _,
                nShow: SW_SHOWNORMAL.0,
                ..Default::default()
            };
            let r = ShellExecuteExW(&mut info);
            CoTaskMemFree(Some(list as *const _));
            r
        })
        .unwrap_or_else(|| Err(windows::core::Error::from_win32()))
        .map_err(|_| anyhow!("没能打开 {name}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(asked: &str) -> Option<String> {
        match find(asked) {
            Found::One(a) => Some(a.name),
            _ => None,
        }
    }

    #[test]
    fn people_do_not_say_the_exact_name() {
        for (asked, name) in [
            ("百度网盘", "百度网盘"), ("百度云盘", "百度网盘"), ("百度云", "百度网盘"), (" 百度网盘软件", "百度网盘"), ("剪映", "剪映专业版"),
            ("photoshop", "Adobe Photoshop 2024"), ("VS Code", "Visual Studio Code"), ("vscode", "Visual Studio Code"), ("qq", "QQ"), ("QQ 音乐", "QQ音乐"),
        ] {
            assert_eq!(one(asked).as_deref(), Some(name), "{asked}");
        }
    }

    #[test]
    fn near_names_are_offered_not_opened() {
        // 没装微信，不能拿企业微信顶替
        assert_eq!(find("微信"), Found::Close(vec!["企业微信".into()]));
        assert!(matches!(find("WPS"), Found::Close(n) if n.len() == 2));
        assert!(matches!(find("百度王盘"), Found::Close(n) if n[0] == "百度网盘"));
        assert!(why_not("WPS").contains("WPS Office"));
        for asked in ["", "网易云音乐", "C:\\x\\a.exe", "QQ & calc", "百度网盘/..", "，。", "终端", "命令提示符", "卸载百度网盘"] {
            assert_eq!(find(asked), Found::None, "{asked}");
        }
        assert!(!why_not("网易云音乐").contains("百度"));
    }

    /// 看看这台电脑上能打开哪些：cargo test live_start_menu -- --ignored --nocapture
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn live_start_menu() {
        let t = Instant::now();
        let apps = shell::on_shell_thread(shell::read).unwrap();
        println!("{} 个，{} ms", apps.len(), t.elapsed().as_millis());
        println!("{}", apps.iter().map(|a| a.name.as_str()).collect::<Vec<_>>().join("、"));
        for asked in std::env::var("ASK").unwrap_or_default().split(',') {
            println!("{asked} → {:?}", search(&apps, asked));
        }
    }

    #[test]
    fn a_window_is_recognised_by_program_or_title() {
        let pan = App { name: "百度网盘".into(), id: "x".into(), exe: Some("baidunetdisk.exe".into()) };
        assert!(pan.owns("传输列表", "BaiduNetdisk.exe") && pan.owns("百度网盘", "BaiduNetdiskUnite.exe"));
        assert!(!pan.owns("百度网盘 下载_百度搜索", "chrome.exe"));
        let paint = App { name: "画图".into(), id: "x".into(), exe: None };
        assert!(paint.owns("无标题 - 画图", "mspaint.exe") && !paint.owns("怎么画图", "chrome.exe"));
    }

    #[test]
    fn shells_and_uninstallers_are_left_out() {
        let ok = |n: &str, id: &str, t: &str| allowed(n, id, Some(t).filter(|t| !t.is_empty()));
        for (n, id, t) in [
            ("百度网盘", "D:\\BaiduNetdisk.exe", "D:\\BaiduNetdisk.exe"), ("某某策略终端", "a", "C:\\x\\Client.exe"), ("断箭", "steam://rungameid/1604270", "steam://rungameid/1604270"),
            ("画图", "Microsoft.Paint_8wekyb3d8bbwe!App", ""), ("微信", "w", "D:\\Weixin\\Weixin.exe"), ("Nodepad", "x", "C:\\NodeTool.exe"),
        ] {
            assert!(ok(n, id, t), "{n}");
        }
        for (n, id, t) in [
            ("卸载百度网盘", "a", "D:\\uninst.exe"), ("清理", "a", "D:\\x\\WeMeetUninstall.exe"), ("命令提示符", "a", "C:\\Windows\\system32\\cmd.exe"), ("随便起名", "a", "C:\\Windows\\System32\\CMD.EXE"),
            ("Windows PowerShell ISE", "a", "C:\\x\\PowerShell_ISE.exe"), ("Git Bash", "a", "C:\\Git\\git-bash.exe"), ("Node.js", "a", "C:\\node.exe"), ("Python 3.12 (64-bit)", "a", "C:\\python.exe"),
            ("IDLE", "PythonSoftwareFoundation.Python.3.11_q!Idle", ""), ("终端", "Microsoft.WindowsTerminal_8!App", ""), ("SQL 工具", "a", "C:\\runpsql.bat"), ("服务", "a", "C:\\services.msc"),
            ("注册表编辑器", "a", "C:\\Windows\\regedit.exe"), ("运行", "Microsoft.Windows.Shell.RunDialog", "::{2559A1F3}"), ("官网", "http://a.com/", "http://a.com/"), ("说不清", "Some.Id", ""), ("", "a", "C:\\a.exe"),
        ] {
            assert!(!ok(n, id, t), "{n}");
        }
    }
}
