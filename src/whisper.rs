//! 本地 Whisper 对照：调用 whisper.cpp 的 whisper-server（Opensky 自带的同一个程序）

use std::time::Instant;

use anyhow::{bail, Context, Result};

use crate::audio::wav_bytes_16k;

/// 发送整段音频，返回（文本，耗时毫秒）。
/// URL 以 `/v1/audio/transcriptions` 结尾时按 OpenAI 兼容格式请求，否则按 whisper.cpp 的 `/inference` 格式。
pub async fn transcribe(url: &str, pcm: &[i16], language: Option<&str>) -> Result<(String, f64)> {
    // 本机服务不走代理
    let client = reqwest::Client::builder().no_proxy().build()?;
    let file = reqwest::multipart::Part::bytes(wav_bytes_16k(pcm)?).file_name("audio.wav").mime_str("audio/wav")?;
    let mut form = reqwest::multipart::Form::new().part("file", file).text("response_format", "json").text("temperature", "0");
    if url.trim_end_matches('/').ends_with("/v1/audio/transcriptions") {
        form = form.text("model", "whisper-1");
    }
    if let Some(lang) = language {
        form = form.text("language", lang.to_string());
    }
    let t0 = Instant::now();
    let resp = client.post(url).multipart(form).send().await.with_context(|| format!("请求本地 Whisper 失败：{url}"))?;
    let status = resp.status();
    let body: serde_json::Value = resp.json().await.context("本地 Whisper 返回的不是 JSON")?;
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    if !status.is_success() {
        bail!("本地 Whisper 返回 HTTP {status}：{body}");
    }
    let text = body.get("text").and_then(|t| t.as_str()).unwrap_or_default().trim().to_string();
    Ok((text, ms))
}
