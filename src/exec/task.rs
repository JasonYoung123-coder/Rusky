//! 规划循环（`desktop.task`）：截图 → 问模型 → 模型给一批步骤 → 每一步过安全门控执行 → 再截图，最多 20 轮。
//!
//! 照 Opensky 的 chat-completions.js：
//! - 每轮只带最新的截图，上一轮的截图和控件提示发完就从对话里删掉
//! - 只认唯一的 `desktop` 工具，每次只能调用一次，同一个调用编号不能重复；不符合就停下
//! - 模型用文字回答就结束；20 轮还没结束就暂停
//! - 停止按钮随时生效，正在等模型回复也会立刻停下

use std::collections::HashSet;
use std::future::Future;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use super::agent::types_first;
use super::guard::{Guard, GuardError, Signal, SETTLE_MS};
use super::safety::Step;
use super::{commands, frame, native, run, screen, sketch, talk};
use crate::keystore;
use crate::model::{self, Client, ModelConfig, BATCH};
use crate::voice::Emit;

pub const ROUNDS: usize = 20;
/// 一个任务里，没过校验的步骤最多让模型改几次
const REFUSALS: usize = 3;
/// 一个任务里，因为画面变了、或重复了没效果的动作而没做的步骤，最多连续让模型照新截图重来几次
const MOVED: usize = 3;
/// 接着上一个任务说（"再加一行""改成红色"）时，带上最近几次的原话和结果；隔久了就不带
const REMEMBER: usize = 6;
const REMEMBER_FOR: Duration = Duration::from_secs(600);

/// 一次任务：人说了什么，做了什么、答了什么。只在内存里，不带截图
struct Turn {
    at: Instant,
    asked: String,
    outcome: String,
}

static TURNS: Mutex<Vec<Turn>> = Mutex::new(Vec::new());

fn clip(s: &str, max: usize) -> String {
    if s.chars().count() <= max { s.to_string() } else { s.chars().take(max).collect::<String>() + "…" }
}

/// 最近几次任务，写在这次要求的前面。不写成模型自己说过的话：那样它会照着"做过什么"的格式回答，而不动手
fn earlier(turns: &[Turn], now: Instant) -> String {
    let fresh: Vec<&Turn> = turns.iter().filter(|t| now.saturating_duration_since(t.at) < REMEMBER_FOR).collect();
    let lines: Vec<String> =
        fresh[fresh.len().saturating_sub(REMEMBER)..].iter().map(|t| format!("- Asked: {}\n  Result: {}", clip(&t.asked, 500), t.outcome)).collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("Earlier requests, already handled. Use them only to understand what this request refers to, never repeat them:\n{}\n\nThe request now: ", lines.join("\n"))
}

/// 这次任务的结果，给下一次任务看
fn outcome(did: &[String], result: &Value) -> String {
    let done = if did.is_empty() { String::new() } else { format!("did {}. ", clip(&did.join("; "), 800)) };
    let end = match (result["ok"] == true, result["cancelled"] == true) {
        (true, _) => result["answer"].as_str().unwrap_or("").to_string(),
        (_, true) => "(The user stopped this task.)".into(),
        _ => format!("(Not finished: {})", result["error"].as_str().unwrap_or("unknown")),
    };
    done + &clip(&end, 800)
}

/// 做过的一步，记给下一次任务看；打的字写出来，"再来一遍"才知道是什么
fn record(step: &Step) -> String {
    match step.action.as_str() {
        "type" => format!("typed \"{}\"", clip(step.text.as_deref().unwrap_or(""), 200)),
        _ => describe(step),
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskParams {
    pub text: String,
    /// all / clicks / matters / never
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub model: ModelConfig,
    /// 把前台窗口的控件名和位置也发给模型（默认不发，和 Opensky 一样要人同意）
    #[serde(default)]
    pub share_controls: bool,
}

fn fail(error: impl Into<String>, rounds: usize) -> Value {
    json!({ "ok": false, "error": error.into(), "rounds": rounds, "cancelled": false })
}

fn stopped(rounds: usize) -> Value {
    json!({ "ok": false, "error": "已停止", "rounds": rounds, "cancelled": true })
}

/// 等待期间每 100 毫秒看一眼停止开关，以及人有没有说新的话
async fn abortable<T>(work: impl Future<Output = T>, signal: &Signal) -> Option<T> {
    tokio::select! {
        r = work => Some(r),
        _ = async { while !signal.aborted() && !talk::said() { tokio::time::sleep(Duration::from_millis(100)).await } } => None,
    }
}

/// 模型给的工具参数 → 步骤和给了多少步。多出 BATCH 的不做（步骤有先后，做前面的总是对的），留下的要通过和 desktop.run 相同的校验
pub fn steps_from(arguments: &str) -> anyhow::Result<(Vec<Step>, usize)> {
    let mut v: Value = serde_json::from_str(arguments).map_err(|_| anyhow::anyhow!("模型给的步骤不是合法的 JSON，图形里的属性请用单引号"))?;
    // 偶尔会多包一层：{"arguments": "{\"steps\": …}"}
    if let Some(inner) = v.get("arguments").and_then(Value::as_str).and_then(|a| serde_json::from_str(a).ok()) {
        v = inner;
    }
    let mut steps: Vec<Step> = serde_json::from_value(v.get("steps").cloned().unwrap_or(Value::Null)).map_err(|_| anyhow::anyhow!("模型给的步骤格式不对"))?;
    let given = steps.len();
    steps.truncate(BATCH);
    // 刚打开程序就画，画布在哪还没看到：先停在这里，看过新画面再画
    if let Some(i) = steps.iter().position(|s| s.action == "open") {
        if let Some(j) = steps.iter().skip(i).position(|s| s.action == "sketch") {
            steps.truncate(i + j);
        }
    }
    commands::name_apps(&mut steps);
    run::validate(&steps)?;
    Ok((steps, given))
}

/// 要画的图里有悬空的部件时，给模型的说明
fn loose(steps: &[Step]) -> Option<String> {
    steps.iter().filter(|s| s.action == "sketch").find_map(|s| sketch::floating(&sketch::strokes(s.text.as_deref()?).ok()?))
}

/// 画图的位置超出画布的，收进来
fn into_canvas(steps: &mut [Step], shot: &frame::Frame) {
    for s in steps.iter_mut().filter(|s| s.action == "sketch") {
        if let (Some(x), Some(y), Some(w), Some(h)) = (s.x, s.y, s.w, s.h) {
            let (x, y, w, h) = frame::inside_canvas(shot, (x, y, w, h));
            (s.x, s.y, s.w, s.h) = (Some(x), Some(y), Some(w), Some(h));
        }
    }
}

/// 给界面看的一步：模型给的点击带坐标，不是"在鼠标位置"
pub fn describe(step: &Step) -> String {
    let at = |name: &str| match (step.x, step.y) {
        (Some(x), Some(y)) => format!("{name}（{x:.0}, {y:.0}）"),
        _ => commands::label(step),
    };
    match step.action.as_str() {
        "click" => at("点击"),
        "double_click" => at("双击"),
        "right_click" => at("右键点击"),
        "label" | "box" | "line" => "在屏幕上标注".into(),
        _ => commands::label(step),
    }
}

/// 整批步骤没过校验时给模型的答复
fn refusal(reason: &str) -> String {
    format!("None of these steps ran. {reason}. Use only the listed actions and supported keys, or find another way.")
}

/// 第 `done`+1 步动手之前发现画面或前台窗口变了：前面的做了，这一步和后面的都没做
fn moved(done: usize, total: usize) -> String {
    format!("{done} of {total} steps ran. The target changed before step {}, so it and the rest did not run. Inspect the new image and continue from there.", done + 1)
}

/// 第 `done`+1 步和上一次没有看到效果的动作一样，没有做
fn repeated(done: usize, total: usize) -> String {
    format!("{done} of {total} steps ran. Step {} repeats an action that had no visible effect, so it and the rest did not run. It may already be in effect, such as a tool that is already selected. Go on to the next thing or try another way.", done + 1)
}

/// 第 `done`+1 步时人开口说了新的话
fn interrupted(done: usize, total: usize) -> String {
    format!("{done} of {total} steps ran. The user spoke during step {}, so it may be partly done and the rest did not run.", done + 1)
}

/// 上一轮的截图和控件提示已经用过了，只留下第一段文字，省流量也省模型的上下文
fn forget_picture(messages: &mut [Value]) {
    if let Some(content) = messages.last_mut().and_then(|m| m.get_mut("content")).and_then(Value::as_array_mut) {
        content.truncate(1);
    }
}

/// 这一轮给模型的话：人刚说的优先，否则只是"画面更新了"
fn words(round: usize, goal: &str, said: &[String]) -> String {
    match (round, said.is_empty()) {
        (0, _) => goal.to_string(),
        (_, true) => "Updated screen after your actions.".to_string(),
        _ => format!("The user just said: {}\nThis takes priority over what you were doing. Here is the current screen.", said.join("\n")),
    }
}

pub fn task(params: TaskParams, emit: Emit, data_dir: &Path) -> Value {
    let mut asked = vec![params.text.trim().to_string()];
    let mut did = Vec::new();
    let result = work(&params, &emit, data_dir, &mut asked, &mut did);
    // 一轮都没做（没填密钥、已有任务在做……）的不记
    if result["rounds"].as_u64().unwrap_or(0) > 0 {
        let mut turns = TURNS.lock().unwrap();
        turns.push(Turn { at: Instant::now(), asked: asked.join("\n"), outcome: outcome(&did, &result) });
        let extra = turns.len().saturating_sub(REMEMBER);
        turns.drain(..extra);
    }
    result
}

fn work(params: &TaskParams, emit: &Emit, data_dir: &Path, asked: &mut Vec<String>, did: &mut Vec<String>) -> Value {
    let text = asked[0].clone();
    if text.is_empty() || text.chars().count() > 2000 {
        return fail("任务要在 1–2000 字之间", 0);
    }
    let endpoint = match model::endpoint(&params.model) {
        Ok(e) => e,
        Err(e) => return fail(e.to_string(), 0),
    };
    let key = keystore::model::load(data_dir, &endpoint.provider);
    if key.is_none() && endpoint.provider == "deepseek" {
        return fail("还没有填 DeepSeek 的密钥：请在 设置 → 桌面操作 里填写", 0);
    }
    let label = endpoint.label.clone();
    let client = match Client::new(endpoint, key) {
        Ok(c) => c,
        Err(_) => return fail("建立网络连接失败", 0),
    };
    let mut g = Guard::new(run::desktop(&params.mode, emit));
    let signal = g.signal();
    let Some(_running) = run::register(signal.clone()) else {
        return fail("已有桌面任务在执行", 0);
    };
    let _open = talk::open();
    commands::reset();
    let Some(bounds) = screen::display_bounds() else {
        return fail("读不到主显示器", 0);
    };
    let handle = tokio::runtime::Handle::current();
    let progress = |round: usize, phase: &str, steps: Option<Vec<String>>| {
        emit("desktop.task", json!({ "round": round + 1, "phase": phase, "steps": steps }));
    };
    let mut messages = vec![json!({ "role": "system", "content": format!("{}{}", model::instructions(), native::clock()) })];
    let text = earlier(&TURNS.lock().unwrap(), Instant::now()) + &text;
    let mut refused = 0;
    let mut changes = 0;
    let mut seen = HashSet::new();
    let mut redrawn = false;
    let mut marks = Vec::new();
    let mut left = ROUNDS;
    let mut rounds = 0;
    while left > 0 {
        let round = rounds;
        rounds += 1;
        // 正在说话就等他说完再看屏幕
        while !talk::quiet() && !signal.aborted() {
            std::thread::sleep(Duration::from_millis(30));
        }
        if signal.aborted() {
            return stopped(round);
        }
        let said = talk::take();
        if !said.is_empty() {
            // 新的要求重新计轮数，之前试错的次数也不算了
            asked.extend(said.iter().cloned());
            (left, refused, changes, redrawn) = (ROUNDS, 0, 0, false);
        }
        left -= 1;
        progress(round, "look", None);
        // 不用上一步刚做完那一瞬间的画面：界面可能还没画完，模型会看到旧内容，下一步也会被判成"目标变了"
        if round > 0 {
            std::thread::sleep(Duration::from_millis(SETTLE_MS));
        }
        let Some(shot) = screen::capture().map(Arc::new) else {
            return fail("截图失败", round);
        };
        let window = native::foreground();
        let hint = g.observe(Some(shot.clone()), params.share_controls);
        let picture = format!("data:image/png;base64,{}", frame::base64(&frame::png(&shot)));
        let mut content = vec![json!({ "type": "text", "text": words(round, &text, &said) })];
        if !hint.is_empty() {
            content.push(json!({ "type": "text", "text": hint }));
        }
        content.push(json!({ "type": "image_url", "image_url": { "url": picture } }));
        messages.push(json!({ "role": "user", "content": content }));

        progress(round, "think", None);
        let reply = match handle.block_on(abortable(client.chat(&messages), &signal)) {
            None if signal.aborted() => return stopped(round),
            // 等回复时人又说了话：这次的回复不要了，连同新的话重新问
            None => {
                forget_picture(&mut messages);
                continue;
            }
            Some(Err(e)) => return fail(e.to_string(), round + 1),
            Some(Ok(r)) => r,
        };
        if signal.aborted() {
            return stopped(round + 1);
        }
        if reply.tool_calls.is_empty() {
            let answer = reply.content.as_deref().unwrap_or("").trim();
            if answer.is_empty() {
                return fail(format!("{label} 没有给出回答"), round + 1);
            }
            // 话音刚落：接着做，不收尾
            while !talk::quiet() && !signal.aborted() {
                std::thread::sleep(Duration::from_millis(30));
            }
            if signal.aborted() {
                return stopped(round + 1);
            }
            if !talk::finish() {
                forget_picture(&mut messages);
                messages.push(reply.message);
                continue;
            }
            return json!({ "ok": true, "answer": answer, "rounds": round + 1 });
        }
        let call = &reply.tool_calls[0];
        if reply.tool_calls.len() != 1 || call.name != "desktop" || call.id.is_empty() {
            return fail(format!("{label} 请求了不支持的工具，已停止"), round + 1);
        }
        if !seen.insert(call.id.clone()) {
            return fail(format!("{label} 重复了同一个请求，已暂停"), round + 1);
        }
        let (steps, given) = match steps_from(&call.arguments) {
            Ok((mut s, given)) => {
                into_canvas(&mut s, &shot);
                (s, given)
            }
            // 整批都没执行。告诉模型哪里不行，让它换个做法；一直改不对就停
            Err(e) => {
                refused += 1;
                if refused > REFUSALS {
                    return fail(e.to_string(), round + 1);
                }
                forget_picture(&mut messages);
                let mut message = reply.message;
                // 多半是图形里的双引号没转义。坏的 JSON 不能原样带回去，服务端会拒收
                if serde_json::from_str::<Value>(&call.arguments).is_err() {
                    if let Some(a) = message.pointer_mut("/tool_calls/0/function/arguments") {
                        *a = json!("{}");
                    }
                }
                messages.push(message);
                messages.push(json!({ "role": "tool", "tool_call_id": call.id, "content": refusal(&e.to_string()) }));
                continue;
            }
        };
        // 画之前先看部件有没有脱开，让模型改一次。再给的就照画：也许本来就该分开
        if !redrawn {
            if let Some(why) = loose(&steps) {
                redrawn = true;
                forget_picture(&mut messages);
                messages.push(reply.message);
                messages.push(json!({ "role": "tool", "tool_call_id": call.id, "content": why }));
                continue;
            }
        }
        progress(round, "act", Some(steps.iter().map(describe).collect()));
        // 打字和按键会落到前台窗口，所以它必须还是截图里的那个
        let result = if types_first(&steps) && native::foreground() != window {
            Err((0, GuardError::TargetChanged))
        } else {
            run::batch(&mut g, &steps, bounds, false, &mut marks, emit)
        };
        let ran = match &result {
            Ok(f) => f.len(),
            Err((done, _)) => *done,
        };
        did.extend(steps.iter().take(ran).map(record));
        let feedback = match result {
            Ok(mut f) => {
                // 有进展，之前的小磕碰就不算了
                (refused, changes) = (0, 0);
                if given > steps.len() {
                    f.push(format!("Only the first {} of {given} steps were taken.", steps.len()));
                }
                f
            }
            // 没有做，也不会再做一次：告诉模型，别因为点了一下已经选中的工具就整个停下
            Err((done, GuardError::NoEffect)) if !signal.aborted() && changes < MOVED => {
                changes += 1;
                vec![repeated(done, steps.len())]
            }
            // 动手之前就发现变了，这一步没做：照新截图重来，要问的会重新问。打到一半换窗口是另一种错误，不重来
            Err((done, GuardError::TargetChanged)) if !signal.aborted() && changes < MOVED => {
                changes += 1;
                vec![moved(done, steps.len())]
            }
            // 人开口说了新的要求：剩下的不做了，照新的来
            Err((done, _)) if !signal.aborted() && talk::said() => vec![interrupted(done, steps.len())],
            Err((_, e)) => {
                // 只有按了停止才算"已停止"；人选了不允许、人接管了键盘鼠标，照实报原因
                let (error, _) = run::failure(&g, &e);
                return json!({ "ok": false, "error": error, "rounds": round + 1, "cancelled": signal.aborted() });
            }
        };
        forget_picture(&mut messages);
        let result = feedback.iter().filter(|f| !f.is_empty()).cloned().collect::<Vec<_>>().join(" ");
        messages.push(reply.message);
        messages.push(json!({ "role": "tool", "tool_call_id": call.id, "content": if result.is_empty() { "Executed".to_string() } else { result } }));
    }
    fail(format!("执行了 {ROUNDS} 轮还没完成，已暂停"), ROUNDS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_from_the_model_are_checked_like_any_other() {
        let ok = steps_from(r#"{"steps":[{"action":"click","x":500,"y":400,"effect":"none"},{"action":"scroll","dy":3,"effect":"none"}]}"#).unwrap().0;
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].effect.as_deref(), Some("none"));
        assert!(steps_from("not json").is_err());
        assert_eq!(steps_from(r#"{"arguments":"{\"steps\":[{\"action\":\"wait\",\"effect\":\"none\"}]}"}"#).unwrap().1, 1);
        // 刚打开程序还没看到画布，图留到下一轮
        let draw = r#"{"action":"sketch","x":300,"y":300,"w":400,"h":400,"text":"<circle cx='50' cy='50' r='9'/>","effect":"none"}"#;
        let both = steps_from(&format!(r#"{{"steps":[{{"action":"open","text":"记事本","effect":"none"}},{{"action":"wait","effect":"none"}},{draw}]}}"#)).unwrap();
        assert_eq!((both.0.len(), both.1), (2, 3));
        assert_eq!(steps_from(&format!(r#"{{"steps":[{draw}]}}"#)).unwrap().0.len(), 1);
        assert!(steps_from(r#"{"steps":"x"}"#).is_err());
        assert!(steps_from(r#"{"steps":[]}"#).is_err());
        assert!(steps_from(r#"{"steps":[{"action":"open","text":"cmd.exe","effect":"run"}]}"#).is_err());
        let named = steps_from(r#"{"steps":[{"action":"open","text":"记事本","effect":"none"}]}"#).unwrap().0;
        assert_eq!(named[0].text.as_deref(), Some("notepad"));
        let many = format!(r#"{{"steps":[{}]}}"#, vec![r#"{"action":"wait","effect":"none"}"#; BATCH + 1].join(","));
        assert_eq!(steps_from(&many).map(|s| (s.0.len(), s.1)).unwrap(), (BATCH, BATCH + 1));
        let line = |path: &str| steps_from(&format!(r#"{{"steps":[{{"action":"drag","path":{path},"curve":true,"effect":"none"}}]}}"#));
        assert_eq!(line(r#"[[100,200],{"x":300,"y":400.5}]"#).unwrap().0[0].path, Some(vec![[100.0, 200.0], [300.0, 400.5]]));
        for bad in ["[]", "[[1,2]]", "[[1,2],[3]]", "[[1,2],[3,1200]]", "null"] {
            assert!(line(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn model_clicks_are_described_with_their_position() {
        let click = Step { action: "click".into(), x: Some(281.4), y: Some(120.0), ..Default::default() };
        assert_eq!(describe(&click), "点击（281, 120）");
        assert_eq!(describe(&Step { action: "box".into(), ..Default::default() }), "在屏幕上标注");
    }

    #[test]
    fn a_refused_batch_is_explained() {
        let e = steps_from(r#"{"steps":[{"action":"press","text":"f5","effect":"none"}]}"#).unwrap_err();
        let t = refusal(&e.to_string());
        assert!(t.starts_with("None of these steps ran.") && t.contains("f5"), "{t}");
    }

    #[test]
    fn a_moved_target_tells_what_ran() {
        let t = moved(1, 3);
        assert!(t.starts_with("1 of 3 steps ran.") && t.contains("before step 2"), "{t}");
    }

    #[test]
    fn the_next_task_knows_what_happened() {
        let typed = Step { action: "type".into(), text: Some("2026-12-20".into()), ..Default::default() };
        let did = vec![record(&Step { action: "open".into(), text: Some("notepad".into()), ..Default::default() }), record(&typed)];
        let o = outcome(&did, &json!({ "ok": true, "answer": "写好了" }));
        assert_eq!(o, "did 打开记事本; typed \"2026-12-20\". 写好了");
        assert!(outcome(&[], &json!({ "ok": false, "error": "超时", "cancelled": false })).contains("Not finished: 超时"));
        assert!(outcome(&[], &json!({ "ok": false, "error": "已停止", "cancelled": true })).contains("stopped"));

        let now = Instant::now() + REMEMBER_FOR * 2;
        let turn = |ago: u64, n: usize| Turn { at: now - Duration::from_secs(ago), asked: format!("第 {n} 次"), outcome: "好了".into() };
        // 太久以前的不带，最多带最近几次
        let mut turns = vec![turn(REMEMBER_FOR.as_secs() + 1, 0)];
        assert!(earlier(&turns, now).is_empty());
        turns.extend((1..=REMEMBER + 1).map(|n| turn(60, n)));
        let m = earlier(&turns, now);
        assert_eq!(m.matches("- Asked: ").count(), REMEMBER);
        assert!(!m.contains("第 1 次") && m.contains("第 2 次") && m.ends_with("The request now: "));
    }

    #[test]
    fn new_words_come_first() {
        assert_eq!(words(0, "打开记事本", &[]), "打开记事本");
        assert!(words(2, "打开记事本", &[]).starts_with("Updated screen"));
        let w = words(2, "打开记事本", &["改成明天".to_string()]);
        assert!(w.contains("改成明天") && !w.contains("打开记事本"));
        assert!(interrupted(1, 3).contains("during step 2"));
    }

    #[test]
    fn old_pictures_are_dropped_from_the_conversation() {
        let mut m = vec![json!({ "role": "user", "content": [{ "type": "text", "text": "做事" }, { "type": "text", "text": "hints" }, { "type": "image_url", "image_url": { "url": "data:" } }] })];
        forget_picture(&mut m);
        assert_eq!(m[0]["content"], json!([{ "type": "text", "text": "做事" }]));
    }

    #[test]
    fn waiting_for_the_model_stops_when_asked() {
        let rt = tokio::runtime::Builder::new_current_thread().enable_time().build().unwrap();
        let signal = Signal::default();
        let s2 = signal.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s2.abort();
        });
        let t = std::time::Instant::now();
        let r = rt.block_on(async { abortable(tokio::time::sleep(Duration::from_secs(30)), &signal).await });
        assert!(r.is_none());
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
