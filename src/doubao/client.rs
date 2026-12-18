//! WebSocket 连接与收发

use std::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use futures_util::{stream::SplitSink, SinkExt, StreamExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest,
    http::{HeaderName, HeaderValue},
    Message,
};
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

use super::protocol::{decode_server_frame, encode_audio, encode_full_request, LastPacketStyle, ServerFrame};
use super::request::{AsrResult, Auth, DoubaoConfig, RequestOptions};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

#[derive(Debug, Clone)]
#[allow(dead_code)] // 事件时间戳留给第 1 阶段的服务模式使用
pub enum AsrEvent {
    /// 一次识别结果。`last` 为真表示服务端的最后一包（最终结果）
    Result { result: AsrResult, last: bool, at: Instant, raw: serde_json::Value },
    /// 服务端错误帧
    Error { code: u32, message: String, at: Instant },
    /// 连接关闭或读取失败
    Closed { reason: String, at: Instant },
}

pub struct Session {
    sink: SplitSink<Ws, Message>,
    seq: i32,
    style: LastPacketStyle,
    finished: bool,
    events: Option<mpsc::UnboundedReceiver<AsrEvent>>,
    /// 握手响应头 X-Tt-Logid，排错时交给火山引擎
    pub log_id: Option<String>,
    /// 建连（含 TLS 握手）耗时
    pub connect_ms: f64,
    pub request_id: String,
}

fn header(name: &'static str, value: &str) -> Result<(HeaderName, HeaderValue)> {
    Ok((HeaderName::from_static(name), HeaderValue::from_str(value).context("请求头包含非法字符")?))
}

impl Session {
    /// 建立连接并发送首包
    pub async fn connect(cfg: &DoubaoConfig, opts: &RequestOptions, style: LastPacketStyle) -> Result<Self> {
        let request_id = uuid::Uuid::new_v4().to_string();
        let connect_id = uuid::Uuid::new_v4().to_string();
        let mut req = cfg.endpoint.url().into_client_request()?;
        let mut headers = vec![
            header("x-api-resource-id", &cfg.resource_id)?,
            header("x-api-request-id", &request_id)?,
            header("x-api-connect-id", &connect_id)?,
            header("x-api-sequence", "-1")?,
        ];
        match &cfg.auth {
            Auth::ApiKey(key) => headers.push(header("x-api-key", key)?),
            Auth::Legacy { app_key, access_key } => {
                headers.push(header("x-api-app-key", app_key)?);
                headers.push(header("x-api-access-key", access_key)?);
            }
        }
        for (k, v) in headers {
            req.headers_mut().insert(k, v);
        }

        let t0 = Instant::now();
        let (ws, resp) = match connect_async(req).await {
            Ok(ok) => ok,
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                let logid = resp.headers().get("x-tt-logid").and_then(|v| v.to_str().ok()).unwrap_or("-").to_string();
                let body = resp.body().as_deref().map(String::from_utf8_lossy).unwrap_or_default().into_owned();
                bail!("握手被拒绝：HTTP {}，logid={logid}，{body}", resp.status());
            }
            Err(e) => return Err(anyhow!(e).context("连接豆包语音服务失败")),
        };
        let connect_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let log_id = resp.headers().get("x-tt-logid").and_then(|v| v.to_str().ok()).map(str::to_string);

        let (mut sink, mut stream) = ws.split();
        sink.send(Message::Binary(encode_full_request(&opts.to_json(), 1)?)).await.context("发送首包失败")?;

        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Some(msg) = stream.next().await {
                let at = Instant::now();
                match msg {
                    Ok(Message::Binary(buf)) => match decode_server_frame(&buf) {
                        Ok(ServerFrame::Response { json, last, .. }) => {
                            let raw = json.unwrap_or(serde_json::Value::Null);
                            let result = AsrResult::from_response(&raw).unwrap_or_default();
                            let _ = tx.send(AsrEvent::Result { result, last, at, raw });
                            if last {
                                break;
                            }
                        }
                        Ok(ServerFrame::Error { code, message }) => {
                            let _ = tx.send(AsrEvent::Error { code, message, at });
                            break;
                        }
                        Err(e) => {
                            let _ = tx.send(AsrEvent::Error { code: 0, message: format!("无法解析服务端帧：{e:#}"), at });
                            break;
                        }
                    },
                    Ok(Message::Close(frame)) => {
                        let reason = frame.map(|f| format!("{} {}", f.code, f.reason)).unwrap_or_else(|| "服务端关闭连接".into());
                        let _ = tx.send(AsrEvent::Closed { reason, at });
                        return;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        let _ = tx.send(AsrEvent::Closed { reason: e.to_string(), at });
                        return;
                    }
                }
            }
            let _ = tx.send(AsrEvent::Closed { reason: "结束".into(), at: Instant::now() });
        });

        Ok(Self { sink, seq: 1, style, finished: false, events: Some(rx), log_id, connect_ms, request_id })
    }

    /// 取出事件接收端（只能取一次）
    pub fn take_events(&mut self) -> mpsc::UnboundedReceiver<AsrEvent> {
        self.events.take().expect("事件接收端已被取走")
    }

    /// 发送一段 16 kHz 单声道 PCM16 音频，建议 200 ms（3200 个采样）一包
    pub async fn send_audio(&mut self, pcm: &[i16]) -> Result<()> {
        if self.finished {
            bail!("已经发送过最后一包");
        }
        self.seq += 1;
        let frame = encode_audio(&pcm_bytes(pcm), self.seq, false, self.style)?;
        self.sink.send(Message::Binary(frame)).await.context("发送音频失败")
    }

    /// 发送最后一包（可以带剩余音频，也可以为空）
    pub async fn finish(&mut self, tail: &[i16]) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        self.seq += 1;
        let frame = encode_audio(&pcm_bytes(tail), self.seq, true, self.style)?;
        self.sink.send(Message::Binary(frame)).await.context("发送最后一包失败")
    }

    pub async fn close(mut self) {
        let _ = self.sink.close().await;
    }
}

pub fn pcm_bytes(pcm: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(pcm.len() * 2);
    for s in pcm {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}
