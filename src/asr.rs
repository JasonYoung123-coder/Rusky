//! 一次流式识别的完整流程：建连 → 按 200 ms 发包 → 收结果 → 统计时延

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::mpsc;

use crate::audio::{self, Mic, CHUNK_SAMPLES, TARGET_RATE};
use crate::doubao::{AsrEvent, DoubaoConfig, LastPacketStyle, RequestOptions, Session};
use crate::metrics::{self, fmt_ms, percentile};
use crate::whisper;

pub enum Source {
    /// 已有音频，按实时节奏发送；`speed` > 1 表示加速发送
    Samples { pcm: Vec<i16>, speed: f64 },
    /// 麦克风，按回车结束
    Mic { device: Option<String> },
}

#[derive(Debug, Default, Clone)]
pub struct StreamReport {
    pub text: String,
    pub connect_ms: f64,
    /// 第一包音频发出 → 第一次出现非空文字
    pub first_text_ms: Option<f64>,
    /// 最后一包发出 → 收到最终结果
    pub tail_ms: Option<f64>,
    pub final_received: bool,
    pub error: Option<String>,
    pub log_id: Option<String>,
    pub request_id: String,
    pub responses: usize,
    pub audio_ms: f64,
    pub audio: Vec<i16>,
}

#[derive(Default)]
struct Marks {
    first_sent: Option<Instant>,
    last_sent: Option<Instant>,
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

pub async fn run(cfg: &DoubaoConfig, opts: &RequestOptions, style: LastPacketStyle, source: Source, live: bool, verbose: bool) -> Result<StreamReport> {
    let mut session = Session::connect(cfg, opts, style).await?;
    let mut events = session.take_events();
    let mut report = StreamReport { connect_ms: session.connect_ms, log_id: session.log_id.clone(), request_id: session.request_id.clone(), ..Default::default() };
    let marks = Arc::new(Mutex::new(Marks::default()));

    let send_marks = marks.clone();
    let sender = async move {
        let mut sent: Vec<i16> = Vec::new();
        match source {
            Source::Samples { pcm, speed } => {
                let pause = Duration::from_secs_f64(0.2 / speed.max(0.01));
                let chunks: Vec<&[i16]> = pcm.chunks(CHUNK_SAMPLES).collect();
                if chunks.is_empty() {
                    session.finish(&[]).await?;
                    send_marks.lock().unwrap().last_sent = Some(Instant::now());
                }
                for (i, chunk) in chunks.iter().enumerate() {
                    if i == 0 {
                        send_marks.lock().unwrap().first_sent = Some(Instant::now());
                    }
                    if i + 1 == chunks.len() {
                        session.finish(chunk).await?;
                        send_marks.lock().unwrap().last_sent = Some(Instant::now());
                    } else {
                        session.send_audio(chunk).await?;
                        tokio::time::sleep(pause).await;
                    }
                }
                drop(chunks);
                sent = pcm;
            }
            Source::Mic { device } => {
                let (tx, mut rx) = mpsc::unbounded_channel();
                let mic = Mic::start(device, tx)?;
                eprintln!("麦克风：{}（{} Hz，{} 声道）。开始说话，说完按回车。", mic.info.device, mic.info.sample_rate, mic.info.channels);
                let mut stop = tokio::task::spawn_blocking(|| {
                    let mut line = String::new();
                    let _ = std::io::stdin().read_line(&mut line);
                });
                let mut buf: Vec<i16> = Vec::new();
                loop {
                    tokio::select! {
                        frag = rx.recv() => {
                            let Some(frag) = frag else { break };
                            buf.extend_from_slice(&frag);
                            while buf.len() >= CHUNK_SAMPLES {
                                let chunk: Vec<i16> = buf.drain(..CHUNK_SAMPLES).collect();
                                if send_marks.lock().unwrap().first_sent.is_none() {
                                    send_marks.lock().unwrap().first_sent = Some(Instant::now());
                                }
                                session.send_audio(&chunk).await?;
                                sent.extend_from_slice(&chunk);
                            }
                        }
                        _ = &mut stop => break,
                    }
                }
                drop(mic);
                while let Ok(frag) = rx.try_recv() {
                    buf.extend_from_slice(&frag);
                }
                session.finish(&buf).await?;
                send_marks.lock().unwrap().last_sent = Some(Instant::now());
                sent.extend_from_slice(&buf);
            }
        }
        anyhow::Ok((session, sent))
    };

    let recv_marks = marks.clone();
    let receiver = async move {
        let mut r = StreamReport::default();
        loop {
            let ev = match tokio::time::timeout(Duration::from_secs(30), events.recv()).await {
                Ok(Some(ev)) => ev,
                Ok(None) => break,
                Err(_) => {
                    r.error = Some("30 秒内没有收到服务端响应".into());
                    break;
                }
            };
            match ev {
                AsrEvent::Result { result, last, at, raw } => {
                    r.responses += 1;
                    if verbose {
                        eprintln!("\n[响应 {}{}] {raw}", r.responses, if last { "，最后一包" } else { "" });
                    }
                    if !result.text.is_empty() {
                        if r.first_text_ms.is_none() {
                            if let Some(t) = recv_marks.lock().unwrap().first_sent {
                                r.first_text_ms = Some(ms(at.saturating_duration_since(t)));
                            }
                        }
                        r.text = result.text.clone();
                        if live {
                            print!("\r\x1b[2K{}", r.text);
                            let _ = std::io::stdout().flush();
                        }
                    }
                    if last {
                        r.final_received = true;
                        if let Some(t) = recv_marks.lock().unwrap().last_sent {
                            r.tail_ms = Some(ms(at.saturating_duration_since(t)));
                        }
                        break;
                    }
                }
                AsrEvent::Error { code, message, .. } => {
                    r.error = Some(format!("服务端错误 {code}：{message}"));
                    break;
                }
                AsrEvent::Closed { reason, .. } => {
                    if !r.final_received {
                        r.error.get_or_insert(format!("连接已关闭：{reason}"));
                    }
                    break;
                }
            }
        }
        if live {
            println!();
        }
        r
    };

    let (sent, r) = tokio::join!(sender, receiver);
    let (session, audio) = sent?;
    session.close().await;
    report.text = r.text;
    report.first_text_ms = r.first_text_ms;
    report.tail_ms = r.tail_ms;
    report.final_received = r.final_received;
    report.error = r.error;
    report.responses = r.responses;
    report.audio_ms = audio.len() as f64 * 1000.0 / TARGET_RATE as f64;
    report.audio = audio;
    Ok(report)
}

pub fn print_report(r: &StreamReport) {
    println!("识别结果：{}", if r.text.is_empty() { "（空）" } else { &r.text });
    println!("音频时长：{:.1} s", r.audio_ms / 1000.0);
    println!("建连耗时：{:.0} ms", r.connect_ms);
    println!("首字时延（第一包发出 → 第一次出字）：{}", fmt_ms(r.first_text_ms));
    println!("尾字时延（最后一包发出 → 最终结果）：{}", fmt_ms(r.tail_ms));
    println!("响应包数：{}", r.responses);
    println!("logid：{}，request-id：{}", r.log_id.as_deref().unwrap_or("-"), r.request_id);
    if let Some(e) = &r.error {
        println!("错误：{e}");
    }
}

pub struct EvalArgs<'a> {
    pub dir: &'a Path,
    pub speed: f64,
    pub whisper_url: Option<&'a str>,
    pub whisper_language: Option<&'a str>,
    pub out: Option<PathBuf>,
}

struct Row {
    name: String,
    reference: String,
    doubao: Result<StreamReport, String>,
    whisper: Option<Result<(String, f64), String>>,
}

/// 批量对比：目录里每个 xxx.wav 配一个同名 xxx.txt（参考文本，UTF-8）
pub async fn eval(cfg: &DoubaoConfig, opts: &RequestOptions, style: LastPacketStyle, a: EvalArgs<'_>) -> Result<()> {
    let mut wavs: Vec<PathBuf> = std::fs::read_dir(a.dir)
        .with_context(|| format!("读不了目录：{}", a.dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("wav")))
        .collect();
    wavs.sort();
    if wavs.is_empty() {
        anyhow::bail!("目录里没有 .wav 文件");
    }

    let mut rows = Vec::new();
    for (i, wav) in wavs.iter().enumerate() {
        let name = wav.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let txt = wav.with_extension("txt");
        let reference = std::fs::read_to_string(&txt).map(|s| s.trim().trim_start_matches('\u{feff}').to_string()).unwrap_or_default();
        eprintln!("[{}/{}] {name}", i + 1, wavs.len());
        let pcm = audio::read_wav_16k(wav)?;
        let doubao = run(cfg, opts, style, Source::Samples { pcm: pcm.clone(), speed: a.speed }, false, false).await.map_err(|e| format!("{e:#}"));
        let whisper = match a.whisper_url {
            Some(url) => Some(whisper::transcribe(url, &pcm, a.whisper_language).await.map_err(|e| format!("{e:#}"))),
            None => None,
        };
        rows.push(Row { name, reference, doubao, whisper });
    }

    let md = render_eval(&rows, a.whisper_url.is_some());
    println!("{md}");
    if let Some(out) = a.out {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        std::fs::write(&out, &md).with_context(|| format!("写报告失败：{}", out.display()))?;
        eprintln!("报告已写入 {}", out.display());
    }
    Ok(())
}

fn render_eval(rows: &[Row], with_whisper: bool) -> String {
    let mut md = String::new();
    let mut ref_chars = 0usize;
    let (mut d_err, mut w_err) = (0usize, 0usize);
    let (mut d_first, mut d_tail, mut w_ms) = (Vec::new(), Vec::new(), Vec::new());
    let (mut d_fail, mut w_fail, mut no_ref) = (0, 0, 0);

    md.push_str("| 文件 | 参考文本 | 豆包结果 | 豆包 CER | 首字 | 尾字 |");
    if with_whisper {
        md.push_str(" Whisper 结果 | Whisper CER | Whisper 耗时 |");
    }
    md.push('\n');
    md.push_str(if with_whisper { "|---|---|---|---|---|---|---|---|---|\n" } else { "|---|---|---|---|---|---|\n" });

    for r in rows {
        let reference = metrics::normalize(&r.reference);
        let has_ref = !reference.is_empty();
        if has_ref {
            ref_chars += reference.len();
        } else {
            no_ref += 1;
        }
        let cell = |s: &str| s.replace('|', "\\|");
        let (d_text, d_cer, first, tail) = match &r.doubao {
            Ok(rep) if rep.error.is_none() || !rep.text.is_empty() => {
                if let Some(v) = rep.first_text_ms {
                    d_first.push(v);
                }
                if let Some(v) = rep.tail_ms {
                    d_tail.push(v);
                }
                let e = metrics::edit_distance(&reference, &metrics::normalize(&rep.text));
                if has_ref {
                    d_err += e;
                }
                (rep.text.clone(), if has_ref { format!("{:.1}%", 100.0 * e as f64 / reference.len() as f64) } else { "-".into() }, fmt_ms(rep.first_text_ms), fmt_ms(rep.tail_ms))
            }
            Ok(rep) => {
                d_fail += 1;
                (format!("失败：{}", rep.error.clone().unwrap_or_default()), "-".into(), "-".into(), "-".into())
            }
            Err(e) => {
                d_fail += 1;
                (format!("失败：{e}"), "-".into(), "-".into(), "-".into())
            }
        };
        md.push_str(&format!("| {} | {} | {} | {} | {} | {} |", cell(&r.name), cell(&r.reference), cell(&d_text), d_cer, first, tail));
        if with_whisper {
            match &r.whisper {
                Some(Ok((text, t))) => {
                    w_ms.push(*t);
                    let e = metrics::edit_distance(&reference, &metrics::normalize(text));
                    if has_ref {
                        w_err += e;
                    }
                    let c = if has_ref { format!("{:.1}%", 100.0 * e as f64 / reference.len() as f64) } else { "-".into() };
                    md.push_str(&format!(" {} | {} | {:.0} ms |", cell(text), c, t));
                }
                Some(Err(e)) => {
                    w_fail += 1;
                    md.push_str(&format!(" 失败：{} | - | - |", cell(e)));
                }
                None => md.push_str(" - | - | - |"),
            }
        }
        md.push('\n');
    }

    md.push_str("\n### 汇总\n\n");
    md.push_str(&format!("- 样本数：{}（缺参考文本 {} 条，不计入字错误率）\n", rows.len(), no_ref));
    let rate = |err: usize| if ref_chars == 0 { "-".to_string() } else { format!("{:.2}%", 100.0 * err as f64 / ref_chars as f64) };
    md.push_str(&format!("- 豆包：字错误率 {}，失败 {} 条；首字时延 p50 {}，尾字时延 p50 {} / p95 {}\n", rate(d_err), d_fail, fmt_ms(percentile(&d_first, 50.0)), fmt_ms(percentile(&d_tail, 50.0)), fmt_ms(percentile(&d_tail, 95.0))));
    if with_whisper {
        md.push_str(&format!("- 本地 Whisper：字错误率 {}，失败 {} 条；整段识别耗时 p50 {} / p95 {}（说完后才开始算，对应豆包的尾字时延）\n", rate(w_err), w_fail, fmt_ms(percentile(&w_ms, 50.0)), fmt_ms(percentile(&w_ms, 95.0))));
    }
    md.push_str("- 字错误率按字符编辑距离计算，已去掉空白和标点、英文转小写；\"三点\"与\"3点\"这类写法差异会计为错误。\n");
    md
}
