# Rusky

Rusky 是一个用 Rust 写的 Windows 桌面语音输入与桌面执行引擎，目标是用一个常驻的原生进程替代 Opensky 式的 PowerShell 方案：启动更快、能设超时、不需要常驻脚本解释器。

它目前作为 [megaMaster](#与-megamaster-配合) 的侧车进程运行，也可以单独用命令行做测量。

## 现状

| 阶段 | 内容 | 状态 |
|---|---|---|
| 第 0 阶段 | 技术验证：豆包流式识别、麦克风采集、控件树读取（UIA）、SendInput 测速 | 已完成，结果见下文 |
| 第 1 阶段 | 语音输入服务：按住说话热键、豆包流式识别、本地 Whisper 备用、密钥加密保存 | 已完成，已接入 megaMaster |
| 第 2、3 阶段 | 用语音发起桌面任务（读控件树、点击、输入） | 未开始 |

只支持 Windows（热键、DPAPI、UIA 都是 Windows API）。

## 服务模式

`rusky serve --data-dir <目录>` 是给宿主程序（目前是 megaMaster Core）用的，一般不需要手动运行。

- **监听与认证**：只监听 127.0.0.1，端口随机。宿主通过环境变量 `RUSKY_TOKEN` 传入令牌（至少 16 个字符），连接时 URL 必须带上 `?token=<令牌>`；请求带有 Origin 头的连接一律拒绝，网页无法连进来。
- **启动握手**：准备好后在标准输出打印一行 `RUSKY_READY {"port":..,"version":..}`。
- **协议**：在 WebSocket 上走 JSON-RPC 2.0。
  - 方法：`status`、`config.set`、`key.set`、`key.clear`、`voice.start`、`voice.stop`、`voice.cancel`、`ping`。
  - 通知：`voice.state`、`voice.level`、`voice.partial`、`voice.final`、`voice.canceled`。
- **按住说话热键**：用低级键盘钩子实现，默认是右 Ctrl，可选右 Alt、F8–F10、Scroll Lock、Pause。按住期间如果按了别的键，就当作快捷键，这一段不录音；短于 300 毫秒的也不算；程序注入的按键会被忽略。
- **识别**：录音和连接豆包同时进行，连上之前的音频先缓存，不丢开头。豆包没配密钥、连不上或出错时，把整段录音交给本机的 whisper.cpp 服务（`whisper-server`）再识别一次。
- **密钥保存**：用 Windows DPAPI 加密后存为 `<数据目录>/voice-key.bin`，只有本机当前用户能解开；密钥不会通过接口返回。也可以改用环境变量（见下文）。
- **自动退出**：宿主退出后，Rusky 的标准输入会关闭，Rusky 随之退出，不留孤儿进程。

## 与 megaMaster 配合

megaMaster 在设置里开启「语音输入」后按需启动 Rusky，按以下顺序查找程序：环境变量 `MM_RUSKY` → 安装包里的 `bin/rusky.exe` → 开发时 `rusky/target/release/rusky.exe`（把本仓库克隆到 megaMaster 目录下的 `rusky/`）。

## 准备

1. 安装 Rust：工具链选 stable-x86_64-pc-windows-msvc，并装好 Visual Studio 生成工具（C++ 桌面开发）。
2. 设置豆包语音的密钥。不要把密钥写进代码或提交到仓库。

```powershell
# 新版控制台：
$env:DOUBAO_API_KEY = "<你的 API Key>"
# 旧版控制台改用下面两个：
# $env:DOUBAO_APP_KEY = "..."; $env:DOUBAO_ACCESS_KEY = "..."
# 可选，默认是 2.0 小时版 volc.seedasr.sauc.duration
# $env:DOUBAO_RESOURCE_ID = "volc.bigasr.sauc.duration"
```

3. 编译：

```powershell
cargo build --release
cargo test
```

## 命令

| 命令 | 作用 |
|---|---|
| `rusky devices` | 列出麦克风 |
| `rusky asr-mic [--save x.wav]` | 麦克风实时识别，按回车结束，打印首字/尾字时延 |
| `rusky asr-file x.wav` | 把 WAV 按实时节奏发给豆包 |
| `rusky asr-eval <目录> --out reports/eval.md` | 批量评测：每个 `a.wav` 配一个 `a.txt` 参考文本，输出字错误率与时延分位数 |
| `rusky uia-probe [--window 标题] --powershell` | 读取窗口控件树并计时，同时跑 Opensky 式 PowerShell 对照组；不给 `--window` 时 3 秒后读前台窗口 |
| `rusky input-probe` | 测 SendInput 耗时（只发原地鼠标移动） |

所有识别命令都可以加 `--whisper http://127.0.0.1:8178/inference`，同时用本地 whisper.cpp 识别一遍作对照。

调参与排错：

- `-v`：打印首包和服务端每一包的原始 JSON。
- `--endpoint async|stream|nostream`：切换接口。
- `--end-window 600`：调整断句的静音判定时长（毫秒）。
- `--hotword Codex`：添加热词，可重复。
- `--extra '{"request":{...}}'`：试验文档里没写清楚的参数。
- `--last-packet no-sequence`：试另一种最后一包写法。

## 第 0 阶段要回答的问题（豆包部分待用真实密钥验证）

1. 最后一包标志：官方示例代码用 `0b0011` 加负序号，文档摘要写的是 `0b0010`。分别用 `--last-packet negative-sequence` 和 `--last-packet no-sequence` 各跑一次，看哪种能正常收到最终结果。
2. 热词：确认格式（`corpus.context`）和条数上限，看加热词后 megaMaster、Codex、智能体名称等词的识别是否改善。
3. 断句：确认 `end_window_size` 的默认值和最小值，看它对尾字时延有多大影响。
4. 准确率与速度：录 50–100 条真实指令（可用 `asr-mic --save`），对比豆包和本地 Whisper 的字错误率与时延。
5. 控件树读取速度：Rust 原生 UIA 与 PowerShell 方案对比冷启动和读取整棵控件树的耗时，在资源管理器、Chrome、VS Code、微信等窗口上各测一次。

## 已有的实测结果（2026-12-17）

**控件树读取**：每格是读取 4 次的中位数；PowerShell 的数字是进程启动后（已热）的读取耗时。

| 窗口 | Rust 原生 UIA（整棵子树缓存） | PowerShell + .NET UIA | 控件数（Rust / .NET） |
|---|---|---|---|
| 飞书（Electron） | 209 ms | 231 ms | 478 / 478 |
| 系统设置（UWP） | 177 ms | 137 ms | 78 / 78 |
| 资源管理器 | 约 470 ms | 约 290 ms | 270 / 236 |

- 读取耗时主要花在目标应用的 provider 上，换成 Rust 实现基本没有变快；只在资源管理器上 .NET 明显更快。原因是 .NET 自带的客户端代理处理 Win32 控件的方式不同，返回的元素也更少。
- Rust 的实际优势在冷启动：初始化只要约 5 ms，PowerShell 方案启动要 350–560 ms。此外不需要常驻 PowerShell 进程，也能设超时（2 秒内没响应的应用会直接报超时，不会卡住）。
- 一次取回整棵缓存子树比 `FindAllBuildCache` 快 10–40%，已设为默认。用环境变量 `RUSKY_UIA=findall` 可以切回旧做法；`RUSKY_UIA` 的其他实验开关见 `src/desktop.rs`。
- 结论：控件树的读取时延要靠"只读需要的部分"来降，比如只读焦点附近的子树、做增量缓存、订阅 UIA 事件，换语言本身不能解决。

**SendInput**：500 次调用的 p50 为 0.21 ms，p95 为 0.48 ms，可以忽略不计。

**豆包连接**：直连握手正常，用无效密钥测试时服务端返回 401 和 logid。识别效果的实测需要先设置真实密钥。

## 安全

- 密钥只从环境变量读取，日志里不会打印。
- 连接豆包时不读取 `HTTPS_PROXY`，直接连国内服务器。
- 读取控件树时，密码框的名称一律隐去。

## 许可

MIT，见 [LICENSE](LICENSE)。
