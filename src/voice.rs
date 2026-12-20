//! 语音会话：一次"按住说话"从开麦到出最终结果的全过程
//!
//! 1. 先开麦克风，同时连豆包；连上之前录到的音频先缓存，连上后一次补发，不丢开头
//! 2. 说话过程中按 200 ms 一包发出，中间结果实时推送
//! 3. 松开后发最后一包，等最终结果（最多 8 秒）
//! 4. 豆包没配密钥、连不上或出错时，如果配置了本地 Whisper，用整段录音再识别一次
//! 5. 太短（< 300 ms）或被取消的，不发起识别

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};

use crate::audio::{Mic, CHUNK_SAMPLES, TARGET_RATE};
use crate::doubao::{AsrEvent, Auth, DoubaoConfig, Endpoint, LastPacketStyle, RequestOptions, Session};
use crate::whisper;

/// 默认热词：Agent 名称和常用词（豆包对中英混说的专有名词容易认错）
pub const DEFAULT_HOTWORDS: &[&str] = &["megaMaster", "Claude Code", "Claude", "Codex", "WorkBuddy", "CodeBuddy", "Codely", "Gemini", "豆包", "Agent", "worktree"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct VoiceConfig {
    pub hotkey: String,
    pub endpoint: String,
    pub resource_id: String,
    pub hotwords: Vec<String>,
    pub end_window: Option<u32>,
    pub whisper_url: Option<String>,
    pub device: Option<String>,
    pub max_seconds: u32,
    pub last_packet: String,
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            hotkey: "RightCtrl".into(),
            endpoint: "async".into(),
            resource_id: crate::doubao::request::DEFAULT_RESOURCE_ID.into(),
            hotwords: Vec::new(),
            end_window: None,
            whisper_url: None,
            device: None,
            max_seconds: 60,
            last_packet: "negative-sequence".into(),
        }
    }
}

impl VoiceConfig {
    fn endpoint(&self) -> Endpoint {
        match self.endpoint.as_str() {
            "stream" => Endpoint::Stream,
            "nostream" => Endpoint::Nostream,
            _ => Endpoint::Async,
        }
    }
    fn style(&self) -> LastPacketStyle {
        if self.last_packet == "no-sequence" { LastPacketStyle::NoSequence } else { LastPacketStyle::NegativeSequence }
    }
    fn request(&self) -> RequestOptions {
        let mut hotwords: Vec<String> = DEFAULT_HOTWORDS.iter().map(|s| s.to_string()).collect();
        for w in &self.hotwords {
            let w = w.trim();
            if !w.is_empty() && !hotwords.iter().any(|x| x == w) {
                hotwords.push(w.to_string());
            }
        }
        RequestOptions { end_window_size: self.end_window, hotwords, uid: "megamaster".into(), ..Default::default() }
    }
}

pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    Finish,
    Cancel,
}

struct Active {
    id: String,
    source: String,
    stop: Option<oneshot::Sender<Stop>>,
}

#[derive(Clone)]
pub struct Manager {
    active: Arc<Mutex<Option<Active>>>,
    emit: Emit,
}

impl Manager {
    pub fn new(emit: Emit) -> Self {
        Self { active: Arc::new(Mutex::new(None)), emit }
    }

    /// 当前正在进行的会话（id, 来源）
    pub fn current(&self) -> Option<(String, String)> {
        self.active.lock().unwrap().as_ref().map(|a| (a.id.clone(), a.source.clone()))
    }

    /// 开始一次识别；已有进行中的就返回它的 id
    pub fn start(&self, source: &str, cfg: VoiceConfig, auth: Option<Auth>) -> String {
        let mut slot = self.active.lock().unwrap();
        if let Some(a) = slot.as_ref() {
            return a.id.clone();
        }
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        let (tx, rx) = oneshot::channel();
        *slot = Some(Active { id: id.clone(), source: source.into(), stop: Some(tx) });
        drop(slot);
        let me = self.clone();
        // 桌面任务看到有人在说话就先停手
        let speaking = crate::exec::talk::speaking();
        // 对着哪个程序说的，按开口那一刻算：megaMaster 据此决定是听写还是操作电脑
        let front = crate::exec::front_pid();
        let (id2, source2) = (id.clone(), source.to_string());
        tokio::spawn(async move {
            run(&id2, &source2, front, cfg, auth, rx, me.emit.clone()).await;
            drop(speaking);
            let mut slot = me.active.lock().unwrap();
            if slot.as_ref().is_some_and(|a| a.id == id2) {
                *slot = None;
            }
        });
        id
    }

    fn signal(&self, only_source: Option<&str>, kind: Stop) -> bool {
        let mut slot = self.active.lock().unwrap();
        match slot.as_mut() {
            Some(a) if only_source.is_none_or(|s| s == a.source) => match a.stop.take() {
                Some(tx) => tx.send(kind).is_ok(),
                None => false,
            },
            _ => false,
        }
    }

    /// 说完了：发最后一包、等最终结果
    pub fn stop(&self, only_source: Option<&str>) -> bool {
        self.signal(only_source, Stop::Finish)
    }

    /// 放弃这一次，不出结果
    pub fn cancel(&self, only_source: Option<&str>) -> bool {
        self.signal(only_source, Stop::Cancel)
    }
}

fn rms(pcm: &[i16]) -> f64 {
    if pcm.is_empty() {
        return 0.0;
    }
    let s: f64 = pcm.iter().map(|&x| (x as f64) * (x as f64)).sum();
    (s / pcm.len() as f64).sqrt() / 32768.0
}

async fn recv_opt(rx: &mut Option<mpsc::UnboundedReceiver<AsrEvent>>) -> Option<AsrEvent> {
    match rx {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

type ConnectTask = tokio::task::JoinHandle<anyhow::Result<Session>>;

async fn join_opt(h: &mut Option<ConnectTask>) -> anyhow::Result<Session> {
    match h {
        Some(j) => j.await.unwrap_or_else(|e| Err(anyhow::anyhow!("连接任务异常：{e}"))),
        None => std::future::pending().await,
    }
}

const MIN_MS: f64 = 300.0;

async fn run(id: &str, source: &str, front: Option<u32>, cfg: VoiceConfig, auth: Option<Auth>, mut stop_rx: oneshot::Receiver<Stop>, emit: Emit) {
    let t0 = Instant::now();
    let ms = |t: Instant| t.saturating_duration_since(t0).as_secs_f64() * 1000.0;
    let state = |s: &str, extra: Value| {
        let mut v = json!({ "id": id, "source": source, "state": s });
        crate::doubao::request::merge(&mut v, &extra);
        emit("voice.state", v);
    };

    // 1. 开麦
    let (frag_tx, mut frag_rx) = mpsc::unbounded_channel::<Vec<i16>>();
    let mic = match Mic::start(cfg.device.clone(), frag_tx) {
        Ok(m) => m,
        Err(e) => {
            emit("voice.final", json!({ "id": id, "source": source, "frontPid": front, "text": "", "error": format!("打不开麦克风：{e:#}") }));
            state("idle", json!({}));
            return;
        }
    };
    state("listening", json!({ "device": mic.info.device, "frontPid": front }));

    // 2. 同时连豆包
    let doubao_cfg = auth.clone().map(|a| DoubaoConfig { endpoint: cfg.endpoint(), auth: a, resource_id: cfg.resource_id.clone() });
    let opts = cfg.request();
    let style = cfg.style();
    let mut connecting: Option<ConnectTask> = doubao_cfg.clone().map(|c| {
        let opts = opts.clone();
        tokio::spawn(async move { Session::connect(&c, &opts, style).await })
    });
    let mut session: Option<Session> = None;
    let mut events: Option<mpsc::UnboundedReceiver<AsrEvent>> = None;
    let mut doubao_err: Option<String> = if auth.is_none() { Some("没有配置豆包语音密钥".into()) } else { None };
    let mut connect_ms = None;
    let mut first_text_ms = None;
    let mut text = String::new();
    let mut final_got = false;

    let mut all: Vec<i16> = Vec::new();
    let mut pending: Vec<i16> = Vec::new();
    let mut level_acc: Vec<i16> = Vec::new();
    let max = tokio::time::sleep(Duration::from_secs(cfg.max_seconds.clamp(5, 300) as u64));
    tokio::pin!(max);

    let stop = loop {
        tokio::select! {
            frag = frag_rx.recv() => {
                let Some(frag) = frag else { break Stop::Finish };
                all.extend_from_slice(&frag);
                level_acc.extend_from_slice(&frag);
                if level_acc.len() >= (TARGET_RATE as usize) / 10 {
                    emit("voice.level", json!({ "id": id, "level": (rms(&level_acc) * 4.0).min(1.0) }));
                    level_acc.clear();
                }
                if doubao_err.is_none() {
                    pending.extend_from_slice(&frag);
                    if let Some(s) = session.as_mut() {
                        while pending.len() >= CHUNK_SAMPLES {
                            let chunk: Vec<i16> = pending.drain(..CHUNK_SAMPLES).collect();
                            if let Err(e) = s.send_audio(&chunk).await {
                                doubao_err = Some(format!("{e:#}"));
                                break;
                            }
                        }
                    }
                }
            }
            r = join_opt(&mut connecting) => {
                connecting = None;
                match r {
                    Ok(mut s) => {
                        connect_ms = Some(ms(Instant::now()));
                        events = Some(s.take_events());
                        session = Some(s);
                    }
                    Err(e) => doubao_err = Some(format!("{e:#}")),
                }
            }
            ev = recv_opt(&mut events) => match ev {
                Some(AsrEvent::Result { result, last, at, .. }) => {
                    if !result.text.is_empty() {
                        first_text_ms.get_or_insert_with(|| ms(at));
                        text = result.text;
                        emit("voice.partial", json!({ "id": id, "text": text }));
                    }
                    if last { final_got = true; }
                }
                Some(AsrEvent::Error { code, message, .. }) => { doubao_err = Some(format!("豆包返回错误 {code}：{message}")); events = None; }
                Some(AsrEvent::Closed { reason, .. }) => { if !final_got { doubao_err.get_or_insert(format!("连接被关闭：{reason}")); } events = None; }
                None => events = None,
            },
            k = &mut stop_rx => break k.unwrap_or(Stop::Cancel),
            _ = &mut max => break Stop::Finish,
        }
    };

    // 3. 关麦，收尾
    drop(mic);
    while let Ok(frag) = frag_rx.try_recv() {
        all.extend_from_slice(&frag);
        pending.extend_from_slice(&frag);
    }
    let audio_ms = all.len() as f64 * 1000.0 / TARGET_RATE as f64;
    if stop == Stop::Cancel || audio_ms < MIN_MS {
        if let Some(s) = session.take() {
            s.close().await;
        }
        if let Some(c) = connecting.take() {
            c.abort();
        }
        emit("voice.canceled", json!({ "id": id, "source": source, "reason": if stop == Stop::Cancel { "canceled" } else { "too-short" } }));
        state("idle", json!({}));
        return;
    }
    state("finishing", json!({}));

    // 还没连上：再等一会儿
    if session.is_none() && doubao_err.is_none() {
        if let Some(c) = connecting.take() {
            match tokio::time::timeout(Duration::from_secs(5), c).await {
                Ok(Ok(Ok(mut s))) => {
                    connect_ms = Some(ms(Instant::now()));
                    events = Some(s.take_events());
                    session = Some(s);
                }
                Ok(Ok(Err(e))) => doubao_err = Some(format!("{e:#}")),
                _ => doubao_err = Some("连接豆包超时".into()),
            }
        }
    }

    let stop_at = Instant::now();
    let mut tail_ms = None;
    if let (Some(s), None) = (session.as_mut(), doubao_err.as_ref()) {
        let mut ok = true;
        while pending.len() > CHUNK_SAMPLES {
            let chunk: Vec<i16> = pending.drain(..CHUNK_SAMPLES).collect();
            if s.send_audio(&chunk).await.is_err() {
                ok = false;
                break;
            }
        }
        if ok {
            if let Err(e) = s.finish(&pending).await {
                doubao_err = Some(format!("{e:#}"));
            }
        }
        let deadline = tokio::time::sleep(Duration::from_secs(8));
        tokio::pin!(deadline);
        while !final_got && doubao_err.is_none() {
            tokio::select! {
                ev = recv_opt(&mut events) => match ev {
                    Some(AsrEvent::Result { result, last, at, .. }) => {
                        if !result.text.is_empty() {
                            first_text_ms.get_or_insert_with(|| ms(at));
                            text = result.text;
                            emit("voice.partial", json!({ "id": id, "text": text }));
                        }
                        if last {
                            final_got = true;
                            tail_ms = Some(at.saturating_duration_since(stop_at).as_secs_f64() * 1000.0);
                        }
                    }
                    Some(AsrEvent::Error { code, message, .. }) => doubao_err = Some(format!("豆包返回错误 {code}：{message}")),
                    Some(AsrEvent::Closed { reason, .. }) => { if !final_got { doubao_err = Some(format!("连接被关闭：{reason}")); } }
                    None => { if !final_got { doubao_err = Some("连接已结束，没有收到最终结果".into()); } }
                },
                _ = &mut deadline => doubao_err = Some("等待最终结果超时".into()),
            }
        }
    }
    let log_id = session.as_ref().and_then(|s| s.log_id.clone());
    if let Some(s) = session.take() {
        s.close().await;
    }

    // 4. 失败时退回本地 Whisper
    let mut engine = "doubao";
    let mut error = doubao_err.clone();
    if (error.is_some() && !final_got) || (text.is_empty() && error.is_some()) {
        if let Some(url) = cfg.whisper_url.as_deref().filter(|u| !u.trim().is_empty()) {
            match whisper::transcribe(url, &all, Some("zh")).await {
                Ok((t, w_ms)) => {
                    text = t;
                    engine = "whisper";
                    tail_ms = Some(w_ms);
                    error = None;
                }
                Err(e) => error = Some(format!("{}；本地 Whisper 也失败：{e:#}", error.unwrap_or_default())),
            }
        }
    }

    emit(
        "voice.final",
        json!({
            "id": id, "source": source, "frontPid": front, "text": text.trim(), "engine": engine, "error": error,
            "fallbackFrom": if engine == "whisper" { doubao_err } else { None },
            "audioMs": audio_ms.round(), "connectMs": connect_ms.map(f64::round), "firstTextMs": first_text_ms.map(f64::round),
            "tailMs": tail_ms.map(f64::round), "logId": log_id,
        }),
    );
    state("idle", json!({}));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_and_hotwords() {
        let c: VoiceConfig = serde_json::from_value(json!({ "hotkey": "F9", "hotwords": ["Codex", " 接力 ", ""] })).unwrap();
        assert_eq!(c.hotkey, "F9");
        assert_eq!(c.max_seconds, 60);
        let r = c.request();
        assert!(r.hotwords.iter().filter(|w| *w == "Codex").count() == 1);
        assert!(r.hotwords.contains(&"接力".to_string()));
        assert!(!r.hotwords.contains(&String::new()));
    }

    #[test]
    fn rms_levels() {
        assert_eq!(rms(&[]), 0.0);
        assert!((rms(&[16384, -16384]) - 0.5).abs() < 1e-9);
    }
}
