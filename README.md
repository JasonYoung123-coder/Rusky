# Rusky

Rusky 是一个用 Rust 写的 Windows 桌面语音输入与桌面执行引擎，目标是用一个常驻的原生进程替代 Opensky 式的 PowerShell 方案：启动更快、能设超时、不需要常驻脚本解释器。

它目前作为 [megaMaster](#与-megamaster-配合) 的侧车进程运行，也可以单独用命令行做测量。

## 现状

| 阶段 | 内容 | 状态 |
|---|---|---|
| 第 0 阶段 | 技术验证：豆包流式识别、麦克风采集、控件树读取（UIA）、SendInput 测速 | 已完成，结果见下文 |
| 第 1 阶段 | 语音输入服务：按住说话热键、豆包流式识别、本地 Whisper 备用、密钥加密保存 | 已完成，已接入 megaMaster |
| 第 2 阶段 | Rust 执行层：控件快照、安全规则、键鼠输入、人工接管检测、安全门控、审批 | 进行中：底层能力、安全规则、安全门控、截图比对、任务执行、megaMaster 审批面板、即时指令已完成；原生浮层待做 |
| 第 3 阶段 | 模型编排：规划循环、MCP 桌面工具、用语音发起桌面任务 | 未开始 |

只支持 Windows（热键、DPAPI、UIA 都是 Windows API）。

## 服务模式

`rusky serve --data-dir <目录>` 是给宿主程序（目前是 megaMaster Core）用的，一般不需要手动运行。

- **监听与认证**：只监听 127.0.0.1，端口随机。宿主通过环境变量 `RUSKY_TOKEN` 传入令牌（至少 16 个字符），连接时 URL 必须带上 `?token=<令牌>`；请求带有 Origin 头的连接一律拒绝，网页无法连进来。
- **启动握手**：准备好后在标准输出打印一行 `RUSKY_READY {"port":..,"version":..}`。
- **协议**：在 WebSocket 上走 JSON-RPC 2.0。
  - 方法：`status`、`config.set`、`key.set`、`key.clear`、`voice.start`、`voice.stop`、`voice.cancel`、`desktop.front`、`desktop.snapshot`、`desktop.match`、`desktop.run`、`desktop.answer`、`desktop.cancel`、`ping`。
  - 通知：`voice.state`、`voice.level`、`voice.partial`、`voice.final`、`voice.canceled`、`desktop.proposal`、`desktop.closed`、`desktop.step`。
  - `desktop.run` 要等人回答，在后台执行，期间同一连接照常处理其他请求；连接断开时正在执行的任务自动停止。
- **按住说话热键**：用低级键盘钩子实现，默认是右 Ctrl，可选右 Alt、F8–F10、Scroll Lock、Pause。按住期间如果按了别的键，就当作快捷键，这一段不录音；短于 300 毫秒的也不算；程序注入的按键会被忽略。
- **识别**：录音和连接豆包同时进行，连上之前的音频先缓存，不丢开头。豆包没配密钥、连不上或出错时，把整段录音交给本机的 whisper.cpp 服务（`whisper-server`）再识别一次。
- **密钥保存**：用 Windows DPAPI 加密后存为 `<数据目录>/voice-key.bin`，只有本机当前用户能解开；密钥不会通过接口返回。也可以改用环境变量（见下文）。
- **自动退出**：宿主退出后，Rusky 的标准输入会关闭，Rusky 随之退出，不留孤儿进程。

## 桌面执行层（第 2 阶段，进行中）

代码在 `src/exec/`。安全规则和控件读取规则移植自 [Opensky](https://github.com/saadkamal/opensky)（MIT，见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)），原版用 PowerShell + .NET UIA 和 Node FFI，这里换成原生 Rust。

| 模块 | 作用 |
|---|---|
| `controls.rs` | 前台窗口的可点控件：只读按钮、链接、复选框、标签页、单选框、菜单项、开关；输入框、下拉框、密码框、屏幕外和禁用的控件不读。最多 96 个控件、512 个节点、600 毫秒。控件中心必须真能命中它自己。按钮用原生 Invoke 按下，按之前重新核对窗口和控件都没变 |
| `map.rs` | 把快照换成给模型看的地图：只有角色、名字和主显示器画面上的 0–1000 坐标（与截图同一坐标系），原始令牌留在本机；"指出某某按钮"在本机直接处理 |
| `safety.rs` | 控件名过滤（邮箱、网址、令牌、密码字样、长数字一律去掉）；动作风险分级（付款、删除、执行命令、发送、录制、移动、授权）；哪些动作必须确认；没看到效果就不准重复 |
| `takeover.rs` | 人一碰键盘鼠标就让路：检测正在打字、等确认快捷键松开、鼠标漂移容差、点击前精确对准、逐字输入并在每个字前检查前台窗口 |
| `guard.rs` | 安全门控状态机：执行前找出点中的控件、没效果的动作不准重复、按风险决定问不问人；人答应后再核对前台程序、引用原话所在窗口、目标附近画面都没变才放行；正中按钮的点击改用原生 Invoke；执行后比对画面，没变就跳过这批剩下的动作、等新画面。取消开关可从任何线程触发 |
| `frame.rs` / `screen.rs` | 截主显示器（物理像素，缩到长边 1440，与 Opensky 给模型的帧一致）；确认前后比对点击点周围 240×108 的区域，忽略光标闪烁和压缩噪点，新出现的按钮一定能发现 |
| `commands.rs` | 即时指令：整句完全符合固定说法时（"向下滚动""再滚动一点""新建标签页""第三个标签页""按 Ctrl 加 S""输入：…""打开计算器"，以及 Opensky 的英文说法）返回要执行的一步，不经过模型；中文说法支持繁体和客套话，多一个从句或带否定就不算。`desktop.match` 调用它，"在鼠标位置点击"换算成屏幕坐标 |
| `run.rs` | 桌面任务执行器：校验步骤（点击、双击、右键、按键、输入、滚动、打开固定名单里的程序、等待，最多 20 步），逐步过门控；需要确认时推 `desktop.proposal`（动作、目标、风险、程序、原话，点击附目标附近的 PNG 截图和标记），等 `desktop.answer`，24 秒没回答当作不允许；`desktop.cancel` 立刻停止 |
| `keys.rs` / `native.rs` | 快捷键别名归一与校验、SendInput 键鼠输入（导航键带扩展标志）、前台程序识别 |

只读的 `desktop.front`、`desktop.snapshot` 返回的控件只有名字、角色和坐标，不含令牌。会改变桌面状态的 `desktop.run` 由 megaMaster 调用：问题显示在 megaMaster 的审批小窗里（置顶、不抢焦点、截图里看不到），只有那个小窗能"允许"。

即时指令命中后照样交给 `desktop.run`，经过同样的门控：点击、输入和大多数快捷键按设置要人确认；滚动、翻页、切标签、打开固定程序不问。打开程序只认固定名单（计算器、记事本、资源管理器、系统设置、浏览器、Chrome、Edge、日历、邮件、相机和五个常用文件夹），不按名字搜索可执行文件。

Rusky 启动时声明按物理像素处理坐标（Per-Monitor DPI 感知），截图、控件位置和鼠标位置在开了缩放的屏幕上也是同一套坐标。

**即时指令端到端实测（2026-12-18，3840×2160、200% 缩放）**：在鼠标位置点击两次都点中测试窗口的"下一步"（一次点在按钮中央走原生按下，一次点在按钮角上走真实鼠标）；"请向下滚动一下吧。""再滚动一点""按向左键""打开计算器"都执行成功；"帮我把发送按钮改成蓝色""向下滚动然后点击发送"不当作指令。

**审批端到端实测（2026-12-18）**：隔离的 megaMaster 桌面版 + 测试窗口，用真实鼠标点击审批小窗。点"允许"前后前台进程不变（小窗没抢焦点），Rusky 随后原生按下"下一步"并认出画面变化；"删除文件"标为删除、需亲手确认，点"不允许"后没有按下；不带审批钥匙的"允许"被 megaMaster 拒绝；"停止"立刻结束任务。

门控的真机测试需要先打开一个测试窗口（几个按钮，其中"下一步"按下会改字）并放到前台，然后手动运行 `cargo test live_guard -- --ignored --nocapture`。测试只允许按"下一步"，"删除文件"会被问询并拒绝。

**实测（2026-12-18，200% 缩放）**：在一个带 5 个按钮、1 个复选框和 1 个输入框的测试窗口上，带邮箱的按钮和输入框都被排除，"删除文件"和"发送"标为需确认。

| 读取方式 | 每次耗时 |
|---|---|
| Opensky 原版（每次启动 PowerShell 并编译 C#） | 444–639 ms |
| Rusky 命令行（每次新进程，含冷启动） | 74–82 ms |
| Rusky 服务内（常驻，第二次起） | 约 47 ms |

**门控真机测试（同一测试窗口，未优化的调试版）**：读画面和控件 158 ms；核对并用原生 Invoke 按下"下一步" 214 ms；按下后截图比对、认出画面变了 68 ms。"删除文件"被标为删除、需要亲手确认，拒绝后没有按下。

**截图**：3840×2160 主显示器缩到 1440×810，每次 58–67 ms（首次约 100 ms）。屏幕上有动画时连续两帧很少逐像素相同，但整帧比对全部判为"未变"，不会把噪点误当成效果。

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
| `rusky controls [--delay 3]` | 读前台窗口的可点控件，打印给模型看的控件地图、需确认的按钮和耗时（只读） |
| `rusky screen [--save x.bmp]` | 截主显示器并计时，检查静止画面连续两帧是否一致（只读） |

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
- 执行层只读可点控件的名字，不读输入框内容；带邮箱、网址、令牌、长数字的名字不交给模型。
- 判断一个动作要不要确认只依据本机事实；模型声明的后果只能让它多问，不能让它少问。

## 许可

MIT，见 [LICENSE](LICENSE)。移植自 Opensky 的部分保留其 MIT 版权声明，见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
