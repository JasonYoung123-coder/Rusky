//! 音频：读取 WAV、麦克风采集、重采样到 16 kHz 单声道 PCM16

use std::path::Path;
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;

use anyhow::{anyhow, bail, Context, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use tokio::sync::mpsc;

pub const TARGET_RATE: u32 = 16_000;
/// 每包 200 ms，官方文档给出的双向流式最佳包长
pub const CHUNK_SAMPLES: usize = (TARGET_RATE as usize) / 5;

/// 流式重采样：先 FIR 低通防混叠，再线性插值
pub struct Resampler {
    step: f64,
    taps: Vec<f32>,
    history: Vec<f32>,
    filtered: Vec<f32>,
    pos: f64,
    passthrough: bool,
}

impl Resampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        let passthrough = in_rate == out_rate;
        let taps = if in_rate > out_rate {
            // 截止频率取输出奈奎斯特频率的 90%
            lowpass(63, 0.45 * out_rate as f64 / in_rate as f64)
        } else {
            vec![1.0]
        };
        Self {
            step: in_rate as f64 / out_rate as f64,
            history: vec![0.0; taps.len() - 1],
            taps,
            filtered: Vec::new(),
            pos: 0.0,
            passthrough,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        if self.passthrough {
            return input.to_vec();
        }
        // FIR 低通（保留上一段的尾部作为历史）
        let n = self.taps.len();
        let mut buf = std::mem::take(&mut self.history);
        buf.extend_from_slice(input);
        for i in 0..input.len() {
            let mut acc = 0.0f32;
            for (k, t) in self.taps.iter().enumerate() {
                acc += t * buf[i + n - 1 - k];
            }
            self.filtered.push(acc);
        }
        self.history = buf[buf.len() - (n - 1)..].to_vec();

        // 线性插值
        let mut out = Vec::with_capacity((input.len() as f64 / self.step) as usize + 2);
        while self.pos + 1.0 < self.filtered.len() as f64 {
            let i = self.pos.floor() as usize;
            let frac = (self.pos - i as f64) as f32;
            out.push(self.filtered[i] * (1.0 - frac) + self.filtered[i + 1] * frac);
            self.pos += self.step;
        }
        let consumed = (self.pos.floor() as usize).min(self.filtered.len());
        self.filtered.drain(..consumed);
        self.pos -= consumed as f64;
        out
    }
}

/// Blackman 窗 sinc 低通，`cutoff` 为归一化截止频率（相对采样率，0–0.5）
fn lowpass(taps: usize, cutoff: f64) -> Vec<f32> {
    let m = (taps - 1) as f64;
    let mut h: Vec<f64> = (0..taps)
        .map(|i| {
            let x = i as f64 - m / 2.0;
            let sinc = if x == 0.0 { 2.0 * cutoff } else { (2.0 * std::f64::consts::PI * cutoff * x).sin() / (std::f64::consts::PI * x) };
            let w = 0.42 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / m).cos() + 0.08 * (4.0 * std::f64::consts::PI * i as f64 / m).cos();
            sinc * w
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= sum);
    h.into_iter().map(|v| v as f32).collect()
}

pub fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples.iter().map(|s| (s.clamp(-1.0, 1.0) * 32767.0).round() as i16).collect()
}

/// 读取任意 WAV，转成 16 kHz 单声道 PCM16
pub fn read_wav_16k(path: &Path) -> Result<Vec<i16>> {
    let mut reader = hound::WavReader::open(path).with_context(|| format!("打不开 WAV：{}", path.display()))?;
    let spec = reader.spec();
    let channels = spec.channels.max(1) as usize;
    let interleaved: Vec<f32> = match spec.sample_format {
        hound::SampleFormat::Float => reader.samples::<f32>().collect::<Result<_, _>>()?,
        hound::SampleFormat::Int => {
            let scale = (1i64 << (spec.bits_per_sample - 1)) as f32;
            reader.samples::<i32>().map(|s| s.map(|v| v as f32 / scale)).collect::<Result<_, _>>()?
        }
    };
    let mono: Vec<f32> = interleaved.chunks(channels).map(|c| c.iter().sum::<f32>() / channels as f32).collect();
    let mut rs = Resampler::new(spec.sample_rate, TARGET_RATE);
    Ok(to_i16(&rs.process(&mono)))
}

/// 写 16 kHz 单声道 WAV 到内存（发给本地 Whisper 用）
pub fn wav_bytes_16k(pcm: &[i16]) -> Result<Vec<u8>> {
    let spec = hound::WavSpec { channels: 1, sample_rate: TARGET_RATE, bits_per_sample: 16, sample_format: hound::SampleFormat::Int };
    let mut cursor = std::io::Cursor::new(Vec::new());
    {
        let mut w = hound::WavWriter::new(&mut cursor, spec)?;
        for s in pcm {
            w.write_sample(*s)?;
        }
        w.finalize()?;
    }
    Ok(cursor.into_inner())
}

pub fn list_input_devices() -> Result<()> {
    let host = cpal::default_host();
    let default = host.default_input_device().and_then(|d| d.name().ok());
    println!("音频主机：{:?}", host.id());
    for d in host.input_devices()? {
        let name = d.name().unwrap_or_else(|_| "(未知)".into());
        let cfg = d.default_input_config().map(|c| format!("{} Hz，{} 声道，{:?}", c.sample_rate().0, c.channels(), c.sample_format()));
        let mark = if Some(&name) == default.as_ref() { "（默认）" } else { "" };
        println!("- {name}{mark}：{}", cfg.unwrap_or_else(|e| format!("读取配置失败：{e}")));
    }
    Ok(())
}

pub struct MicInfo {
    pub device: String,
    pub sample_rate: u32,
    pub channels: u16,
}

/// 麦克风采集。在独立线程里持有 cpal 流，丢弃本结构体即停止。
pub struct Mic {
    stop: Option<std_mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
    pub info: MicInfo,
}

impl Drop for Mic {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

impl Mic {
    /// 开始采集，16 kHz 单声道 PCM16 片段写入 `tx`（片段长度不固定，由调用方切成 200 ms）
    pub fn start(device_name: Option<String>, tx: mpsc::UnboundedSender<Vec<i16>>) -> Result<Self> {
        let (stop_tx, stop_rx) = std_mpsc::channel::<()>();
        let (init_tx, init_rx) = std_mpsc::channel::<Result<MicInfo>>();
        let thread = std::thread::Builder::new().name("rusky-mic".into()).spawn(move || {
            let built = (|| -> Result<(cpal::Stream, MicInfo)> {
                let host = cpal::default_host();
                let device = match &device_name {
                    Some(want) => host
                        .input_devices()?
                        .find(|d| d.name().map(|n| n.contains(want.as_str())).unwrap_or(false))
                        .ok_or_else(|| anyhow!("找不到名称包含「{want}」的麦克风"))?,
                    None => host.default_input_device().ok_or_else(|| anyhow!("没有默认麦克风"))?,
                };
                let supported = device.default_input_config()?;
                let info = MicInfo {
                    device: device.name().unwrap_or_default(),
                    sample_rate: supported.sample_rate().0,
                    channels: supported.channels(),
                };
                let config: cpal::StreamConfig = supported.clone().into();
                let stream = match supported.sample_format() {
                    cpal::SampleFormat::F32 => build::<f32>(&device, &config, tx.clone())?,
                    cpal::SampleFormat::I16 => build::<i16>(&device, &config, tx.clone())?,
                    cpal::SampleFormat::U16 => build::<u16>(&device, &config, tx.clone())?,
                    cpal::SampleFormat::I32 => build::<i32>(&device, &config, tx.clone())?,
                    other => bail!("不支持的采样格式：{other:?}"),
                };
                stream.play()?;
                Ok((stream, info))
            })();
            match built {
                Ok((stream, info)) => {
                    let _ = init_tx.send(Ok(info));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                }
            }
        })?;
        let info = init_rx.recv().map_err(|_| anyhow!("麦克风线程意外退出"))??;
        Ok(Self { stop: Some(stop_tx), thread: Some(thread), info })
    }
}

fn build<T>(device: &cpal::Device, config: &cpal::StreamConfig, tx: mpsc::UnboundedSender<Vec<i16>>) -> Result<cpal::Stream>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    let channels = config.channels.max(1) as usize;
    let mut rs = Resampler::new(config.sample_rate.0, TARGET_RATE);
    let stream = device.build_input_stream(
        config,
        move |data: &[T], _: &cpal::InputCallbackInfo| {
            let mono: Vec<f32> = data
                .chunks(channels)
                .map(|c| c.iter().map(|s| <f32 as cpal::FromSample<T>>::from_sample_(*s)).sum::<f32>() / channels as f32)
                .collect();
            let out = rs.process(&mono);
            if !out.is_empty() {
                let _ = tx.send(to_i16(&out));
            }
        },
        |e| eprintln!("麦克风错误：{e}"),
        None,
    )?;
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resample_lengths() {
        let mut rs = Resampler::new(48_000, 16_000);
        let mut total = 0;
        for _ in 0..10 {
            total += rs.process(&vec![0.0; 4800]).len();
        }
        // 48000 个输入采样 ≈ 16000 个输出采样
        assert!((15_990..=16_000).contains(&total), "{total}");
    }

    #[test]
    fn resample_keeps_low_tone_and_cuts_high_tone() {
        let tone = |hz: f64, rate: f64, n: usize| -> Vec<f32> {
            (0..n).map(|i| (2.0 * std::f64::consts::PI * hz * i as f64 / rate).sin() as f32 * 0.5).collect()
        };
        let rms = |v: &[f32]| (v.iter().map(|x| x * x).sum::<f32>() / v.len() as f32).sqrt();
        let mut rs = Resampler::new(48_000, 16_000);
        let low = rs.process(&tone(1000.0, 48_000.0, 48_000));
        assert!(rms(&low[200..]) > 0.3, "1 kHz 应基本保留：{}", rms(&low[200..]));
        let mut rs = Resampler::new(48_000, 16_000);
        let high = rs.process(&tone(12_000.0, 48_000.0, 48_000));
        assert!(rms(&high[200..]) < 0.02, "12 kHz 应被滤掉：{}", rms(&high[200..]));
    }

    #[test]
    fn passthrough_at_16k() {
        let mut rs = Resampler::new(16_000, 16_000);
        assert_eq!(rs.process(&[0.1, 0.2]), vec![0.1, 0.2]);
    }
}
