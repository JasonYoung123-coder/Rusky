//! Rusky：用 Rust 写的桌面语音输入与桌面执行引擎（megaMaster 的侧车进程）
//!
//! `rusky serve` 是给 megaMaster Core 用的服务模式（采音、热键、豆包识别、只读的桌面控件快照）。
//! `exec` 是第 2 阶段的桌面执行层：安全规则、控件快照、键鼠输入。
//! 其余子命令是第 0 阶段留下的技术验证工具，用来回答三个问题：
//! 1. 豆包流式识别在我们的网络和口音下，首字/尾字时延和字错误率是多少，比本地 Whisper 好多少；
//! 2. Rust 原生 UI Automation 比 Opensky 的 PowerShell 方案快多少；
//! 3. 协议里文档写得含糊的地方（最后一包标志、热词格式、断句参数）实际怎么工作。

mod asr;
mod audio;
mod desktop;
mod doubao;
mod exec;
mod hotkey;
mod keystore;
mod metrics;
mod model;
mod service;
mod voice;
mod whisper;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Parser, Subcommand};

use doubao::{DoubaoConfig, Endpoint, LastPacketStyle, RequestOptions};

#[derive(Parser)]
#[command(name = "rusky", version, about = "Rusky：桌面语音输入与桌面执行引擎")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// 服务模式：由 megaMaster Core 启动，令牌通过 RUSKY_TOKEN 环境变量传入
    Serve {
        /// 监听端口，0 表示随机
        #[arg(long, default_value_t = 0)]
        port: u16,
        /// 数据目录（保存加密后的密钥）
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// 列出麦克风
    Devices,
    /// 把 WAV 文件按实时节奏流式发给豆包，打印结果与时延
    AsrFile {
        wav: PathBuf,
        /// 发送速度倍数，1 为实时
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        #[command(flatten)]
        doubao: DoubaoArgs,
        /// 同时用本地 Whisper 识别一遍作对照，例如 http://127.0.0.1:8178/inference
        #[arg(long)]
        whisper: Option<String>,
    },
    /// 用麦克风实时识别，按回车结束
    AsrMic {
        /// 麦克风名称（包含即可），默认用系统默认麦克风
        #[arg(long)]
        device: Option<String>,
        #[command(flatten)]
        doubao: DoubaoArgs,
        /// 把录到的音频另存为 WAV（便于加入评测集）
        #[arg(long)]
        save: Option<PathBuf>,
        #[arg(long)]
        whisper: Option<String>,
    },
    /// 批量评测：目录里每个 xxx.wav 配一个同名 xxx.txt 参考文本
    AsrEval {
        dir: PathBuf,
        /// 发送速度倍数。测时延用 1；只测准确率可以调大
        #[arg(long, default_value_t = 1.0)]
        speed: f64,
        #[command(flatten)]
        doubao: DoubaoArgs,
        #[arg(long)]
        whisper: Option<String>,
        /// 报告另存为 Markdown
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// 读取前台窗口的控件树并计时（可与 PowerShell 方案对比）
    UiaProbe {
        /// 等待几秒再读取，用来切换到目标窗口
        #[arg(long, default_value_t = 3)]
        delay: u64,
        /// 按标题指定窗口（包含即可），不再等待切换前台
        #[arg(long)]
        window: Option<String>,
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// 打印前多少个可见控件
        #[arg(long, default_value_t = 30)]
        print: usize,
        /// 同时运行 PowerShell + .NET UIA 对照组
        #[arg(long)]
        powershell: bool,
    },
    /// 读前台窗口的可点控件（第 2 阶段执行层，只读），打印给模型看的控件地图和耗时
    Controls {
        /// 等待几秒再读取，用来切换到目标窗口
        #[arg(long, default_value_t = 3)]
        delay: u64,
        #[arg(long, default_value_t = 3)]
        repeat: usize,
        /// 再用原生 Invoke 按下这个名字的按钮 repeat 次并计时（会真的按下，只对测试窗口用）
        #[arg(long)]
        press: Option<String>,
    },
    /// 截主显示器并计时，检查静止画面连续两帧是否一致（只读）
    Screen {
        #[arg(long, default_value_t = 5)]
        repeat: usize,
        /// 把第一帧存成 BMP 便于核对
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// 浮层自检：存一张合成预览，再真正显示几秒并检查它不进截图
    Overlay {
        #[arg(long, default_value_t = 4)]
        seconds: u64,
        #[arg(long)]
        save: Option<PathBuf>,
    },
    /// 测量 SendInput 调用耗时（只发原地鼠标移动，不改变任何东西）
    InputProbe {
        #[arg(long, default_value_t = 200)]
        repeat: usize,
    },
}

#[derive(Args, Clone)]
struct DoubaoArgs {
    /// 接口：async（推荐）、stream、nostream
    #[arg(long, value_enum, default_value_t = Endpoint::Async)]
    endpoint: Endpoint,
    /// 最后一包的标记方式，文档两处写法不一致，实测确定
    #[arg(long, value_enum, default_value_t = LastPacketStyle::NegativeSequence)]
    last_packet: LastPacketStyle,
    /// 关闭二遍识别
    #[arg(long)]
    no_nonstream: bool,
    /// 关闭语义顺滑
    #[arg(long)]
    no_ddc: bool,
    /// 判停静音时长（毫秒）
    #[arg(long)]
    end_window: Option<u32>,
    /// 热词，可重复，例如 --hotword Codex --hotword megaMaster
    #[arg(long = "hotword")]
    hotwords: Vec<String>,
    /// 合并进首包的额外 JSON，例如 '{"request":{"show_speech_rate":true}}'；字段值为 null 时删除该字段
    #[arg(long)]
    extra: Option<String>,
    /// 打印服务端每一包原始 JSON
    #[arg(long, short)]
    verbose: bool,
}

impl DoubaoArgs {
    fn build(&self) -> Result<(DoubaoConfig, RequestOptions, LastPacketStyle)> {
        let cfg = DoubaoConfig::from_env(self.endpoint)?;
        let extra = match &self.extra {
            Some(s) => Some(serde_json::from_str(s).map_err(|e| anyhow::anyhow!("--extra 不是合法 JSON：{e}"))?),
            None => None,
        };
        let opts = RequestOptions {
            enable_nonstream: !self.no_nonstream,
            enable_ddc: !self.no_ddc,
            end_window_size: self.end_window,
            hotwords: self.hotwords.clone(),
            extra,
            ..Default::default()
        };
        if self.verbose {
            eprintln!("接口：{}\n资源 ID：{}\n鉴权：{:?}\n首包：{}", self.endpoint.url(), cfg.resource_id, cfg.auth, opts.to_json());
        }
        Ok((cfg, opts, self.last_packet))
    }
}

async fn compare_whisper(url: &str, pcm: &[i16]) {
    match whisper::transcribe(url, pcm, Some("zh")).await {
        Ok((text, ms)) => println!("\n本地 Whisper：{text}\n本地 Whisper 耗时（说完后整段识别）：{ms:.0} ms"),
        Err(e) => println!("\n本地 Whisper 失败：{e:#}"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    // 截图、控件坐标、鼠标位置统一用物理像素：屏幕开了缩放时，没声明的话鼠标会按缩放后的坐标走，和截图对不上
    #[cfg(windows)]
    unsafe {
        let _ = windows::Win32::UI::HiDpi::SetProcessDpiAwarenessContext(windows::Win32::UI::HiDpi::DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let cli = Cli::parse();
    match cli.cmd {
        Cmd::Serve { port, data_dir } => service::serve(port, data_dir).await?,
        Cmd::Devices => audio::list_input_devices()?,
        Cmd::AsrFile { wav, speed, doubao, whisper } => {
            let (cfg, opts, style) = doubao.build()?;
            let pcm = audio::read_wav_16k(&wav)?;
            let report = asr::run(&cfg, &opts, style, asr::Source::Samples { pcm, speed }, true, doubao.verbose).await?;
            asr::print_report(&report);
            if let Some(url) = whisper {
                compare_whisper(&url, &report.audio).await;
            }
        }
        Cmd::AsrMic { device, doubao, save, whisper } => {
            let (cfg, opts, style) = doubao.build()?;
            let report = asr::run(&cfg, &opts, style, asr::Source::Mic { device }, true, doubao.verbose).await?;
            asr::print_report(&report);
            if let Some(path) = save {
                std::fs::write(&path, audio::wav_bytes_16k(&report.audio)?)?;
                println!("录音已保存：{}", path.display());
            }
            if let Some(url) = whisper {
                compare_whisper(&url, &report.audio).await;
            }
        }
        Cmd::AsrEval { dir, speed, doubao, whisper, out } => {
            let (cfg, opts, style) = doubao.build()?;
            asr::eval(
                &cfg,
                &opts,
                style,
                asr::EvalArgs { dir: &dir, speed, whisper_url: whisper.as_deref(), whisper_language: Some("zh"), out },
            )
            .await?;
        }
        Cmd::UiaProbe { delay, window, repeat, print, powershell } => {
            desktop::uia_probe(desktop::UiaArgs { delay_secs: delay, window, repeat, print, powershell })?;
        }
        Cmd::InputProbe { repeat } => desktop::input_probe(repeat)?,
        #[cfg(windows)]
        Cmd::Controls { delay, repeat, press } => exec::controls_probe(delay, repeat, press)?,
        #[cfg(not(windows))]
        Cmd::Controls { .. } => anyhow::bail!("只支持 Windows"),
        #[cfg(windows)]
        Cmd::Screen { repeat, save } => exec::screen_probe(repeat, save)?,
        #[cfg(not(windows))]
        Cmd::Screen { .. } => anyhow::bail!("只支持 Windows"),
        #[cfg(windows)]
        Cmd::Overlay { seconds, save } => exec::overlay_probe(seconds, save)?,
        #[cfg(not(windows))]
        Cmd::Overlay { .. } => anyhow::bail!("只支持 Windows"),
    }
    Ok(())
}
