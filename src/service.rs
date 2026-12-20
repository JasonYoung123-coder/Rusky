//! 服务模式：`rusky serve`，由 megaMaster Core 启动
//!
//! - 只监听 127.0.0.1；连接时必须带 `?token=<RUSKY_TOKEN>`
//! - WebSocket 上跑 JSON-RPC 2.0：Core 调方法，rusky 推通知（voice.state / voice.partial / voice.final ...）
//! - 启动完成后在 stdout 打印一行 `RUSKY_READY {"port":..}`
//! - 标准输入关闭（Core 退出）时自动退出，不会留下孤儿进程

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::http::StatusCode;
use tokio_tungstenite::tungstenite::Message;

use crate::hotkey::{self, HotkeyEvent};
use crate::keystore::{self, StoredKey};
use crate::voice::{Emit, Manager, VoiceConfig};

struct State {
    token: String,
    data_dir: PathBuf,
    cfg: Mutex<VoiceConfig>,
    voice: Manager,
    events: broadcast::Sender<String>,
    emit: Emit,
    hotkey_ok: Mutex<Option<String>>,
}

fn notification(method: &str, params: Value) -> String {
    json!({ "jsonrpc": "2.0", "method": method, "params": params }).to_string()
}

pub async fn serve(port: u16, data_dir: PathBuf) -> Result<()> {
    let token = std::env::var("RUSKY_TOKEN").ok().filter(|t| t.len() >= 16).ok_or_else(|| anyhow!("缺少 RUSKY_TOKEN 环境变量（至少 16 个字符）"))?;
    let (events, _) = broadcast::channel::<String>(256);
    let ev2 = events.clone();
    let emit: Emit = Arc::new(move |method: &str, params: Value| {
        let _ = ev2.send(notification(method, params));
    });
    let state = Arc::new(State {
        token,
        data_dir,
        cfg: Mutex::new(VoiceConfig::default()),
        voice: Manager::new(emit.clone()),
        events,
        emit,
        hotkey_ok: Mutex::new(None),
    });

    // 全局热键
    let (hk_tx, mut hk_rx) = tokio::sync::mpsc::unbounded_channel();
    match hotkey::install(hk_tx) {
        Ok(()) => hotkey::set_key(hotkey::vk_of(&state.cfg.lock().unwrap().hotkey).unwrap_or(0)),
        Err(e) => *state.hotkey_ok.lock().unwrap() = Some(format!("{e:#}")),
    }
    let st = state.clone();
    tokio::spawn(async move {
        while let Some(ev) = hk_rx.recv().await {
            match ev {
                HotkeyEvent::Down => {
                    let cfg = st.cfg.lock().unwrap().clone();
                    let (auth, _) = keystore::resolve(&st.data_dir);
                    st.voice.start("hotkey", cfg, auth);
                }
                HotkeyEvent::Up => {
                    st.voice.stop(Some("hotkey"));
                }
                HotkeyEvent::Interrupted => {
                    st.voice.cancel(Some("hotkey"));
                }
            }
        }
    });

    // Core 退出 → 标准输入关闭 → 跟着退出
    tokio::task::spawn_blocking(|| {
        let mut sink = Vec::new();
        let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut sink);
        std::process::exit(0);
    });

    let listener = TcpListener::bind(("127.0.0.1", port)).await.context("监听端口失败")?;
    let port = listener.local_addr()?.port();
    crate::exec::apps::warm();
    println!("RUSKY_READY {}", json!({ "port": port, "version": env!("CARGO_PKG_VERSION") }));
    use std::io::Write;
    std::io::stdout().flush().ok();

    loop {
        let (stream, _) = listener.accept().await?;
        let st = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, st).await {
                eprintln!("[rusky] 连接结束：{e:#}");
            }
        });
    }
}

fn token_ok(req: &Request, token: &str) -> bool {
    let q = req.uri().query().unwrap_or("");
    q.split('&').filter_map(|kv| kv.strip_prefix("token=")).any(|t| constant_eq(t.as_bytes(), token.as_bytes()))
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

async fn handle(stream: TcpStream, st: Arc<State>) -> Result<()> {
    let token = st.token.clone();
    #[allow(clippy::result_large_err)]
    let check = move |req: &Request, resp: Response| -> Result<Response, ErrorResponse> {
        // 浏览器页面不能连（带 Origin 的一律拒绝），只给 Core 用
        if req.headers().contains_key("origin") || !token_ok(req, &token) {
            let mut r = ErrorResponse::new(Some("unauthorized".into()));
            *r.status_mut() = StatusCode::UNAUTHORIZED;
            return Err(r);
        }
        Ok(resp)
    };
    let ws = tokio_tungstenite::accept_hdr_async(stream, check).await?;
    let (mut sink, mut source) = ws.split();
    let mut events = st.events.subscribe();
    // 桌面任务要等人回答，期间这条连接还得收得到回答，所以放到后台跑，结果从这里发回
    let (reply_tx, mut reply_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let result = loop {
        tokio::select! {
            msg = source.next() => {
                let Some(msg) = msg else { break Ok(()) };
                let msg = match msg { Ok(m) => m, Err(e) => break Err(e.into()) };
                match msg {
                    Message::Text(t) if long_running(&t) => {
                        let (st, tx) = (st.clone(), reply_tx.clone());
                        tokio::spawn(async move {
                            if let Some(reply) = dispatch(&st, &t).await {
                                let _ = tx.send(reply);
                            }
                        });
                    }
                    Message::Text(t) => {
                        if let Some(reply) = dispatch(&st, &t).await {
                            sink.send(Message::Text(reply)).await?;
                        }
                    }
                    Message::Ping(p) => sink.send(Message::Pong(p)).await?,
                    Message::Close(_) => break Ok(()),
                    _ => {}
                }
            }
            Some(reply) = reply_rx.recv() => sink.send(Message::Text(reply)).await?,
            ev = events.recv() => match ev {
                Ok(text) => sink.send(Message::Text(text)).await?,
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break Ok(()),
            },
        }
    };
    // Core 断开了，没人能回答问题：停掉桌面任务
    crate::exec::cancel();
    result
}

fn long_running(text: &str) -> bool {
    serde_json::from_str::<Value>(text).ok().and_then(|v| v.get("method").and_then(Value::as_str).map(|m| matches!(m, "desktop.run" | "desktop.task" | "desktop.agent.look" | "desktop.agent.act"))).unwrap_or(false)
}

async fn dispatch(st: &Arc<State>, text: &str) -> Option<String> {
    let req: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => return Some(json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": format!("JSON 解析失败：{e}") } }).to_string()),
    };
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("").to_string();
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let st2 = st.clone();
    let result = tokio::task::spawn_blocking(move || call(&st2, &method, params)).await.unwrap_or_else(|e| Err(anyhow!("内部错误：{e}")));
    let id = id?; // 通知（没有 id）不回复
    Some(match result {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": format!("{e:#}") } }),
    }.to_string())
}

fn status(st: &State) -> Value {
    let cfg = st.cfg.lock().unwrap().clone();
    let (_, key_source) = keystore::resolve(&st.data_dir);
    let devices = list_devices();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "keySource": key_source,
        "modelKeys": keystore::model::saved(&st.data_dir),
        "apps": crate::exec::commands::APPS.iter().map(|a| a.0).collect::<Vec<_>>(),
        "config": cfg,
        "active": st.voice.current().map(|(id, source)| json!({ "id": id, "source": source })),
        "hotkeyError": st.hotkey_ok.lock().unwrap().clone(),
        "hotkeys": hotkey::KEYS.iter().map(|(n, label, _)| json!({ "id": n, "label": label })).collect::<Vec<_>>(),
        "devices": devices,
    })
}

fn list_devices() -> Value {
    use cpal::traits::{DeviceTrait, HostTrait};
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    let names: Vec<String> = host.input_devices().map(|it| it.filter_map(|d| d.name().ok()).collect()).unwrap_or_default();
    json!({ "default": default, "list": names })
}

fn call(st: &Arc<State>, method: &str, params: Value) -> Result<Value> {
    match method {
        "status" => Ok(status(st)),
        "config.set" => {
            let cfg: VoiceConfig = serde_json::from_value(params).context("配置格式不对")?;
            let vk = hotkey::vk_of(&cfg.hotkey).ok_or_else(|| anyhow!("不支持的热键：{}", cfg.hotkey))?;
            hotkey::set_key(vk);
            *st.cfg.lock().unwrap() = cfg;
            Ok(status(st))
        }
        "key.set" => {
            let key: StoredKey = serde_json::from_value(params).context("密钥格式不对")?;
            keystore::save(&st.data_dir, &key)?;
            Ok(json!({ "keySource": "stored" }))
        }
        "key.clear" => {
            keystore::clear(&st.data_dir)?;
            Ok(json!({ "keySource": keystore::resolve(&st.data_dir).1 }))
        }
        "voice.start" => {
            let source = params.get("source").and_then(Value::as_str).unwrap_or("ui").to_string();
            let cfg = st.cfg.lock().unwrap().clone();
            let (auth, _) = keystore::resolve(&st.data_dir);
            let voice = st.voice.clone();
            // Manager::start 里要 tokio::spawn，回到运行时线程上执行
            let id = tokio::runtime::Handle::current().block_on(async move { voice.start(&source, cfg, auth) });
            Ok(json!({ "id": id }))
        }
        "voice.stop" => Ok(json!({ "stopped": st.voice.stop(None) })),
        "voice.cancel" => Ok(json!({ "canceled": st.voice.cancel(None) })),
        "desktop.front" => Ok(crate::exec::front()),
        "desktop.snapshot" => Ok(crate::exec::snapshot()),
        "desktop.run" => {
            crate::exec::talk::placed();
            crate::exec::run_desktop(params, st.emit.clone())
        }
        "desktop.task" => {
            crate::exec::talk::placed();
            crate::exec::run_task(params, st.emit.clone(), &st.data_dir)
        }
        "desktop.agent.look" => crate::exec::agent_look(params, st.emit.clone()),
        "desktop.agent.act" => crate::exec::agent_act(params, st.emit.clone()),
        // 模型密钥只进不出：界面能存、能删、能看存了哪些服务商，看不到密钥本身
        "model.key.set" => {
            let provider = params.get("provider").and_then(Value::as_str).unwrap_or("");
            let key = params.get("key").and_then(Value::as_str).unwrap_or("");
            keystore::model::save(&st.data_dir, provider, key)?;
            Ok(json!({ "saved": keystore::model::saved(&st.data_dir) }))
        }
        "model.key.clear" => {
            let provider = params.get("provider").and_then(Value::as_str).unwrap_or("");
            keystore::model::clear(&st.data_dir, provider)?;
            Ok(json!({ "saved": keystore::model::saved(&st.data_dir) }))
        }
        "desktop.answer" => {
            let r = crate::exec::answer(&params);
            crate::exec::talk::placed();
            r
        }
        // 任务执行中又说了一句：交给正在做的任务。没有任务在听时 accepted 为 false
        "desktop.say" => {
            let accepted = crate::exec::talk::say(params.get("text").and_then(Value::as_str).unwrap_or(""));
            crate::exec::talk::placed();
            Ok(json!({ "accepted": accepted }))
        }
        "desktop.cancel" => Ok(crate::exec::cancel()),
        "desktop.match" => crate::exec::command_match(&params),
        // 只看一眼这句话是不是"打开某个程序再做点什么"，什么都不执行
        "desktop.opens" => Ok(json!({ "app": params.get("text").and_then(Value::as_str).and_then(crate::exec::commands::opens_then) })),
        "ping" => Ok(json!("pong")),
        other => Err(anyhow!("未知方法：{other}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_check() {
        let mk = |q: &str| Request::builder().uri(format!("ws://127.0.0.1:1/{q}")).body(()).unwrap();
        let t = "0123456789abcdef0123";
        assert!(token_ok(&mk(&format!("?token={t}")), t));
        assert!(token_ok(&mk(&format!("?a=1&token={t}")), t));
        assert!(!token_ok(&mk("?token=wrong"), t));
        assert!(!token_ok(&mk(""), t));
        assert!(constant_eq(b"abc", b"abc") && !constant_eq(b"abc", b"abd") && !constant_eq(b"ab", b"abc"));
    }
}
