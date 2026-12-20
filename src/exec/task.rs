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
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};

use super::agent::types_first;
use super::guard::{Guard, GuardError, Signal, SETTLE_MS};
use super::safety::Step;
use super::{commands, frame, native, run, screen};
use crate::keystore;
use crate::model::{self, Client, ModelConfig, BATCH};
use crate::voice::Emit;

pub const ROUNDS: usize = 20;
/// 一个任务里，没过校验的步骤最多让模型改几次
const REFUSALS: usize = 3;
/// 一个任务里，因为画面变了而没做的步骤最多让模型照新截图重来几次
const MOVED: usize = 3;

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

/// 等待期间每 100 毫秒看一眼停止开关
async fn abortable<T>(work: impl Future<Output = T>, signal: &Signal) -> Option<T> {
    tokio::select! {
        r = work => Some(r),
        _ = async { while !signal.aborted() { tokio::time::sleep(Duration::from_millis(100)).await } } => None,
    }
}

/// 模型给的工具参数 → 步骤。最多 BATCH 步，并且要通过和 desktop.run 相同的校验
pub fn steps_from(arguments: &str) -> anyhow::Result<Vec<Step>> {
    let v: Value = serde_json::from_str(arguments).map_err(|_| anyhow::anyhow!("模型给的步骤不是合法的 JSON"))?;
    let mut steps: Vec<Step> = serde_json::from_value(v.get("steps").cloned().unwrap_or(Value::Null)).map_err(|_| anyhow::anyhow!("模型给的步骤格式不对"))?;
    if steps.len() > BATCH {
        anyhow::bail!("模型一次给了 {} 步，最多 {BATCH} 步", steps.len());
    }
    commands::name_apps(&mut steps);
    run::validate(&steps)?;
    Ok(steps)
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
    format!("None of these steps ran. {reason}. Use only the listed actions, app IDs and supported keys, or find another way.")
}

/// 第 `done`+1 步动手之前发现画面或前台窗口变了：前面的做了，这一步和后面的都没做
fn moved(done: usize, total: usize) -> String {
    format!("{done} of {total} steps ran. The target changed before step {}, so it and the rest did not run. Inspect the new image and continue from there.", done + 1)
}

/// 上一轮的截图和控件提示已经用过了，只留下第一段文字，省流量也省模型的上下文
fn forget_picture(messages: &mut [Value]) {
    if let Some(content) = messages.last_mut().and_then(|m| m.get_mut("content")).and_then(Value::as_array_mut) {
        content.truncate(1);
    }
}

pub fn task(params: TaskParams, emit: Emit, data_dir: &Path) -> Value {
    let text = params.text.trim().to_string();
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
    let mut g = Guard::new(run::desktop(&params.mode, &emit));
    let signal = g.signal();
    let Some(_running) = run::register(signal.clone()) else {
        return fail("已有桌面任务在执行", 0);
    };
    commands::reset();
    let Some(bounds) = screen::display_bounds() else {
        return fail("读不到主显示器", 0);
    };
    let handle = tokio::runtime::Handle::current();
    let progress = |round: usize, phase: &str, steps: Option<Vec<String>>| {
        emit("desktop.task", json!({ "round": round + 1, "phase": phase, "steps": steps }));
    };
    let mut messages = vec![json!({ "role": "system", "content": format!("{}{}", model::instructions(), native::clock()) })];
    let mut refused = 0;
    let mut changes = 0;
    let mut seen = HashSet::new();
    let mut marks = Vec::new();
    for round in 0..ROUNDS {
        if signal.aborted() {
            return stopped(round);
        }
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
        let words = if round == 0 { text.clone() } else { "Updated screen after your actions.".to_string() };
        let mut content = vec![json!({ "type": "text", "text": words })];
        if !hint.is_empty() {
            content.push(json!({ "type": "text", "text": hint }));
        }
        content.push(json!({ "type": "image_url", "image_url": { "url": picture } }));
        messages.push(json!({ "role": "user", "content": content }));

        progress(round, "think", None);
        let reply = match handle.block_on(abortable(client.chat(&messages), &signal)) {
            None => return stopped(round),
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
            return json!({ "ok": true, "answer": answer, "rounds": round + 1 });
        }
        let call = &reply.tool_calls[0];
        if reply.tool_calls.len() != 1 || call.name != "desktop" || call.id.is_empty() {
            return fail(format!("{label} 请求了不支持的工具，已停止"), round + 1);
        }
        if !seen.insert(call.id.clone()) {
            return fail(format!("{label} 重复了同一个请求，已暂停"), round + 1);
        }
        let steps = match steps_from(&call.arguments) {
            Ok(s) => s,
            // 整批都没执行。告诉模型哪里不行，让它换个做法；一直改不对就停
            Err(e) => {
                refused += 1;
                if refused > REFUSALS || serde_json::from_str::<Value>(&call.arguments).is_err() {
                    return fail(e.to_string(), round + 1);
                }
                forget_picture(&mut messages);
                messages.push(reply.message);
                messages.push(json!({ "role": "tool", "tool_call_id": call.id, "content": refusal(&e.to_string()) }));
                continue;
            }
        };
        progress(round, "act", Some(steps.iter().map(describe).collect()));
        // 打字和按键会落到前台窗口，所以它必须还是截图里的那个
        let result = if types_first(&steps) && native::foreground() != window {
            Err((0, GuardError::TargetChanged))
        } else {
            run::batch(&mut g, &steps, bounds, false, &mut marks, &emit)
        };
        let feedback = match result {
            Ok(f) => f,
            // 动手之前就发现变了，这一步没做：照新截图重来，要问的会重新问。打到一半换窗口是另一种错误，不重来
            Err((done, GuardError::TargetChanged)) if !signal.aborted() && changes < MOVED => {
                changes += 1;
                vec![moved(done, steps.len())]
            }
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
        let ok = steps_from(r#"{"steps":[{"action":"click","x":500,"y":400,"effect":"none"},{"action":"scroll","dy":3,"effect":"none"}]}"#).unwrap();
        assert_eq!(ok.len(), 2);
        assert_eq!(ok[0].effect.as_deref(), Some("none"));
        assert!(steps_from("not json").is_err());
        assert!(steps_from(r#"{"steps":"x"}"#).is_err());
        assert!(steps_from(r#"{"steps":[]}"#).is_err());
        assert!(steps_from(r#"{"steps":[{"action":"open","text":"cmd.exe","effect":"run"}]}"#).is_err());
        let named = steps_from(r#"{"steps":[{"action":"open","text":"记事本","effect":"none"}]}"#).unwrap();
        assert_eq!(named[0].text.as_deref(), Some("notepad"));
        let nine = format!(r#"{{"steps":[{}]}}"#, vec![r#"{"action":"wait","effect":"none"}"#; BATCH + 1].join(","));
        assert!(steps_from(&nine).is_err());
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
