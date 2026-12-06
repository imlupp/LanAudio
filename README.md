# LanAudio

> Ultra-lightweight Windows LAN audio streaming: WASAPI loopback → UDP → WASAPI shared mode.

![Platform](https://img.shields.io/badge/platform-Windows%2010%20%7C%2011%20x64-0078D4)
![Rust](https://img.shields.io/badge/rust-1.100%2B-dea584)
![License](https://img.shields.io/badge/license-MIT-green)

把一台 Windows 电脑正在播放的声音，通过局域网实时送到另一台 Windows 电脑，和那台电脑自己的游戏/语音声音从同一副耳机出来。

LanAudio 使用 **WASAPI Loopback** 采集、**UDP 单播**传输、**WASAPI 共享模式**播放。不需要虚拟声卡、驱动、服务或安装程序；不写注册表，不改系统默认设备，也不改系统音量。

- **发送端**（例如放直播/视频的电脑）：采集默认播放设备的 loopback，原声音仍从本机音箱/耳机正常播放。
- **接收端**（例如游戏电脑）：在 LanAudio 自己的音频会话里播放，和游戏声音由同一块声卡混合。
- 适合**同一局域网、低延迟、双机**场景；不是公网串流、远程桌面或音乐分发系统。

> 当前版本：**V0.3**。两个入口共享同一套音频代码：`LanAudio.exe`（CLI）和 `LanAudioTray.exe`（Win32 托盘 + 原生设置窗口）。

---

## 界面

| 接收设置 | 发送设置 |
| --- | --- |
| ![接收设置](reports/screenshots/receiver.png) | ![发送设置](reports/screenshots/sender.png) |

| 托盘菜单 | 音量与静音 |
| --- | --- |
| ![托盘菜单](reports/screenshots/tray-menu.png) | ![音量与静音](reports/screenshots/volume-muted.png) |

界面是原生 Win32 控件：没有 Electron、Tauri、WebView、Chromium、GPU 动画或持续重绘。窗口隐藏后停止 UI 定时器，音频线程不访问窗口。

---

## 特性

- **低延迟**：5 ms 一个音频包，240 帧/包，992 字节 UDP 数据报，不超过常见以太网 MTU。
- **事件驱动**：采集、UDP 接收、播放都使用 Windows 事件，不做忙轮询。
- **自适应抖动缓冲**：固定大小环形缓冲 + PI 时钟控制器 + 64-tap/64-phase Kaiser sinc 重采样，长时间运行不会周期性丢样本或补样本。
- **设备跟随**：默认播放设备变化、设备失效、混音格式变化时自动重建；指定设备时只等待该设备恢复。
- **运行时音量**：接收端可在播放中调整 0–100% 或静音，使用原子增益 + 10 ms 线性斜坡，不重建 WASAPI、不重置 Jitter Buffer。
- **流接管**：发送端重启、换设备、静音后恢复产生新流时，旧流的延迟包不会把播放抢回去。
- **轻量**：Release 单文件约 600–670 KB；托盘接收端窗口隐藏时约 18–20 MB Working Set，实测整机 CPU 约 0.02–0.09%。
- **便携**：配置只在程序目录生成 `config.ini`，不写注册表、AppData、ProgramData，不需要管理员权限。
- **原生图标**：窗口标题栏、任务栏和托盘使用同一枚 LanAudio 图标，已编译进 EXE，不依赖外部资源文件。

---

## 下载

从仓库的 [Releases](../../releases/latest) 页面下载最新发布包，例如 `LanAudio-v0.3.zip`。

包内有两个可执行文件：

| 文件 | 用途 |
| --- | --- |
| `LanAudioTray.exe` | 托盘 + 设置窗口，适合日常使用；双击不弹黑框 |
| `LanAudio.exe` | CLI，适合脚本、排障、无桌面环境或自动化测试 |

要求：**Windows 10/11 x64**。使用静态 C 运行库，不需要安装 VC++ Redistributable，也不需要任何第三方 DLL。

发布包不包含在 Git 仓库中；`dist/` 已加入 `.gitignore`，构建产物请通过 GitHub Releases 分发。

---

## 快速开始

### 托盘版（推荐）

1. 在**游戏电脑**双击 `LanAudioTray.exe`。
2. 选择“接收声音”，确认监听端口 `47120`，播放设备保持“系统默认播放设备”，点“启动接收”。
3. 在**直播电脑**双击 `LanAudioTray.exe`，选择“发送声音”，填游戏电脑的局域网 IPv4 地址，点“启动发送”。
4. 接收端状态变为“正在接收音频”后，声音会和游戏声音混合播放。

关闭设置窗口只是隐藏到托盘。右键托盘图标可以打开设置、启动/停止、静音或退出；点“退出”才会结束进程并释放音频设备、Socket 和托盘图标。

音量滑块只改 LanAudio 自己的音频会话，不改 Windows 系统音量，也不改游戏音量。静音会保留原音量，取消静音后恢复。

### CLI

接收端（游戏电脑）：

```powershell
LanAudio.exe receive --port 47120
```

发送端（直播电脑），把 `192.168.1.100` 换成接收端的局域网 IP：

```powershell
LanAudio.exe send --to 192.168.1.100:47120
```

接收端会先攒够 60 ms 音频再开始播放，用于吸收网络抖动。

不知道接收端 IP，可以在接收端运行 `ipconfig` 查看 IPv4 地址；两台机器需要在同一网段。

---

## CLI 参考

```text
LanAudio.exe devices
LanAudio.exe send --to <host>[:port] [--device <名称或ID>] [--tone <Hz>] [--stats]
LanAudio.exe receive [--port <端口>] [--device <名称或ID>] [--volume <增益>]
                     [--buffer-ms <毫秒>] [--from <IP>] [--stats]
LanAudio.exe --help
LanAudio.exe --version
```

### `send`

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--to <host>[:port]` | 必填 | 接收端地址；只写 IP 时端口为 `47120`。只支持 IPv4 |
| `--device <名称或ID>` | 默认播放设备 | 采集这个播放设备的 loopback；指定后不再跟随系统默认设备 |
| `--tone <Hz>` | 无 | 不采集声卡，直接发正弦测试音（1–20000 Hz），用于验证网络和接收端 |
| `--stats` | 关 | 每秒打印一行统计 |

不指定 `--device` 时，发送端会监听默认播放设备变化；从扬声器切到蓝牙/USB 耳机时自动重建 loopback，并生成新的 stream id。

### `receive`

| 参数 | 默认 | 说明 |
| --- | --- | --- |
| `--port <端口>` | `47120` | 监听端口 |
| `--device <名称或ID>` | 默认播放设备 | 在哪个设备上播放；指定设备消失时会等待恢复 |
| `--volume <增益>` | `1.0` | 0–2.0，只作用于 LanAudio 的音频会话 |
| `--buffer-ms <毫秒>` | `60` | 抖动缓冲目标，20–150；Wi-Fi 或网络抖动大时建议 ≥40 |
| `--from <IP>` | 不限 | 只接受这个 IPv4 地址发来的包；不是身份认证 |
| `--stats` | 关 | 每秒打印一行统计 |

### `devices`

列出所有播放设备，带 `*` 的是当前默认设备。每条给出友好名、设备 ID、混音格式和状态。`--device` 接受设备 ID（唯一）或名称的一部分（大小写不敏感）；匹配到多个设备时会报错并列出候选。

### Ctrl+C

任意一端按 Ctrl+C：停止收发、关闭音频设备、关闭 Socket，退出码 0，没有后台进程残留。

---

## 配置

托盘版使用程序目录的 `config.ini`。**只有点击“保存设置”时才写入**；没有配置文件时使用内置默认值。

```ini
# LanAudio settings. Written only when Save is pressed.
role=receive
receiver.port=47120
receiver.device=
receiver.buffer_ms=60
receiver.volume=0.500
receiver.muted=false
sender.host=
sender.port=47120
sender.device=
```

- `receiver.device` / `sender.device` 留空表示“系统默认播放设备”。
- 配置损坏时会在状态栏提示具体行号并回退到默认值，程序仍可运行。
- 写入使用临时文件 + `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`，避免半截文件。
- 程序目录只读时仍可运行，但保存会报错；不会改写到注册表或 AppData。
- 不预置 `config.ini`，首次保存时生成。

---

## 从源码构建

要求：

- Windows 10/11 x64
- Rust stable（测试版本 1.100.1）
- MSVC toolchain（`x86_64-pc-windows-msvc`）
- Windows SDK（`build.rs` 用 `rc.exe` 编译图标资源）

```powershell
cargo build --release --bins
```

产物：

```text
target\release\LanAudio.exe
target\release\LanAudioTray.exe
```

说明：

- Release 配置为 `lto = "fat"`、`codegen-units = 1`、`strip = "symbols"`。
- `.cargo/config.toml` 使用 `+crt-static`，所以不需要 VC++ 运行库。
- 依赖：`wasapi 0.28`（MIT）、`windows 0.62`（MIT OR Apache-2.0）。
- 图标：`assets/LanAudio.ico` 由 `scripts/make_icon.py` 生成；修改图标后重新运行脚本并构建（需要 Pillow）。
- `dist/` 已被 `.gitignore` 忽略；发布包请上传到 GitHub Releases，不要提交二进制到仓库。

### 测试

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release --bins
```

长时漂移测试默认被忽略，可显式运行：

```powershell
cargo test --release --lib two_hours_at_every_clock_offset_stays_stable -- --ignored --nocapture
```

测试覆盖：协议编解码、抖动缓冲/流接管、PI 时钟控制、重采样、WASAPI 格式转换、接收/发送线程 panic 传播、GUI 配置、CLI 解析、真实 UDP 回环和 Ctrl+C。详细记录见 [TESTING.md](TESTING.md)。

---

## 工作原理

### 发送端

- 用 WASAPI 共享模式打开默认播放设备的 loopback（`AUDCLNT_STREAMFLAGS_LOOPBACK`），事件驱动读取。
- 支持 Float32 / Int16 / Int24 / Int32 / Int8，1–32 声道，8–384 kHz；按声道掩码下混为立体声，再重采样到 48 kHz，转成 16-bit。
- 每 5 ms 一包：240 帧 = 960 字节负载，加 32 字节包头共 992 字节。
- 连续 200 ms 没有非零样本时停发（静音门）；声音回来后重新开始，并生成新的 stream id，让接收端重新预缓冲。
- 默认设备变化、设备失效、格式变化通过 `DeviceEventCallbacks` 唤醒采集线程；显式 `--device` 不跟随默认设备。

### 协议（UDP 单播，小端）

```text
偏移  长度  字段
   0     4  magic "LANA"
   4     1  协议版本 (1)
   5     1  保留，必须为 0
   6     2  负载字节数 (4..=960，4 的倍数)
   8     2  采样率 (48000)
  10     1  声道数 (2)
  11     1  样本格式 (1 = signed 16-bit little-endian)
  12     4  stream id（每次发送会话随机，非 0）
  16     4  序号（2^32 回绕）
  20     8  负载第一帧的样本帧位置
  28     4  CRC-32 (IEEE)，覆盖 0..28 与负载
  32   ...  交织立体声帧，每帧 4 字节
```

接收端校验长度、magic、版本、保留位、采样率/声道/格式、CRC、帧数与负载长度；不合格的包丢弃并计数。UDP 接收缓冲区固定为 `MAX_DATAGRAM_LEN + 1`，超长数据报不会造成无界分配。

### 接收端

- UDP 用 `WSAEventSelect` 事件驱动：一次唤醒取走 socket 中已到的所有包。
- 有界环形缓冲，启动时按 `--buffer-ms` 分配好；热路径没有堆分配、锁、日志或多余拷贝。
- 播放用 WASAPI 共享模式，优先使用设备自己的混音格式；设备格式不可用时退回 48 kHz float32 立体声。
- 没有数据 1 秒后停止并重置 stream 释放设备缓冲，但**不销毁设备对象**；来包立刻唤醒并重新启动。
- 设备变化通过 `DeviceEventCallbacks` 唤醒；只有设备 id、状态或混音格式真的不匹配时才重建。
- 设备重建时先停止/重置旧流、暂停播放器、重置重采样器，再按新设备格式重新分配输出 scratch，旧声音不会播到新设备。

### 流接管：旧流不能抢回新流

发送端每次重启、换设备、静音后恢复都会生成新的随机 `stream_id`，序号和帧位置从 0 重新开始。接收端不能简单地把“不同 stream_id”当成“立刻切换”，否则旧流延迟包会和新流反复抢占，缓冲区不断重置。

V0.3 的规则：

- 当前流自己的乱序包、重复包、序号回绕只交给 `SeqTracker`，不切换流。
- 同源新流必须贡献 **3 个不同且序号推进的包**，并且当前流已经安静至少 30 ms，才允许接管。
- 候选流用 `SeqTracker` 去重：同一个包重复三次只算一个；小范围乱序仍能推进；候选 2 秒没有新包就重新开始。
- 不要求新流从 seq≤64 开始。发送端重启后接收端前 1 秒、200 个甚至 1000 个包没收到，只要之后连续收到 3 个推进的包，仍能接管。
- 不同源地址的新流必须等当前流安静至少 750 ms；切换后还有 1.5 s 防抢占保持。
- 被替换的 stream id 进入固定 16 项退休表；旧流延迟包直接丢弃，不会重置播放。

**协议歧义**：如果旧流已被挤出 16 项退休表，它的连续延迟包又恰好在当前流安静 30 ms 后到达，仅靠 UDP 头无法与“中途开始的新流”区分。固定退休表、30 ms 安静、3 个不同推进包和异源保持期把窗口压得很小；要绝对区分，需要在协议里增加会话开始时间/控制包。

### 缓冲与时钟

- 启动时先攒够 `--buffer-ms` 再播放。
- PI 控制器把缓冲深度稳定在目标值：偏低时微调重采样比率让消费慢一点，偏高时快一点，范围 ±1%。
- 不周期性丢样本/补样本，长时间运行不会出现规律性“咔”声。
- 缓冲超过目标 + 200 ms 时一次性追平，避免延迟越积越大。
- 网络断流：缓冲耗尽后淡出到静音，不重复旧音频；发送端回来后从“当前位置 − 目标深度”重新开始。
- 接收设备采样率不是 48 kHz 时，按设备实际采样率换算重采样比率，缓冲深度仍以 48 kHz 输入帧计。

---

## 性能

以下为开发机实测，**不是所有机器的保证值**。同一台 Ryzen 7 8845H / Windows 11 / 16 逻辑处理器，接收端音量 0，tone 440 Hz，本机 UDP 回环，30 秒采样：

| 指标 | V0.3 托盘，窗口隐藏 | V0.3 托盘，窗口显示 |
| --- | ---: | ---: |
| CPU 单核 | 0.39–0.99% | 1.02–1.51% |
| CPU 整机 | 0.024–0.062% | 0.064–0.094% |
| Working Set | 18–20 MB | 18–20 MB |
| Private Bytes | 3.0–3.1 MB | 3.0–3.2 MB |
| 线程数 | 9–10 | 10–12 |
| 句柄数 | 267–292 | 268–293 |

- 停止状态 30 秒 CPU 实测 0%；监听无音频约 0.16–0.70% 单核。
- 窗口显示比隐藏高约 0.4–0.7 个百分点单核，来自 1 Hz 状态刷新和绘制。
- 设置窗口隐藏/显示 100 次：Working Set 17.8→17.9 MB，句柄 223→223；启动/停止 30 次后稳定在约 20.4 MB / 266 句柄，没有继续线性增长。
- V0.2 CLI 与 V0.3 CLI 的差异在 15.6 ms 计时器和系统负载噪声内，不能据此声称音频引擎更快或更慢。

完整数据、测量方法和限制见 [reports/performance.md](reports/performance.md)；原始输出在 [reports/benchmark-results](reports/benchmark-results)。

---

## 已知限制与安全

- **只支持 Windows 10/11 x64**，共享模式；独占模式被其他程序占用时无法打开设备。
- **只传立体声 PCM**；多声道源会下混，接收端不会还原成多声道。
- **只做 IPv4 单播**；IPv6、NAT 穿透、公网访问、多播、自动发现不在范围内。
- **没有加密和身份认证**：任何能向该 UDP 端口发包的人都可以向你的耳机注入声音。`--from` 只能限制来源地址，不能防伪造。请只在可信局域网使用，不要把端口暴露到公网。
- **UDP 没有握手**：发送端显示“正在发送”只表示本机已采集并发出包，不代表接收端已连接或已播放。
- `--buffer-ms 20` 是可行下限，但 5 ms 一个包加上 Wi-Fi 抖动很容易欠载；除非网络很干净，建议 ≥40。
- 发送端在完全没有声音时按设计不发包，接收端 1 秒后释放设备；这是正常行为，不是断线。
- 托盘版按启动时的系统 DPI 缩放；移动到不同 DPI 显示器不会自动重排。
- 真实双机、USB 声卡拔插、游戏帧时间、2 小时墙钟等未在当前环境验证，详见 [TESTING.md](TESTING.md) 的 `NOT TESTED` 清单。

---

## 项目结构

```text
src/
  audio/        WASAPI 格式转换、重采样
  buffer/       抖动缓冲、播放、PI 时钟控制
  network/      UDP 协议、序号跟踪
  gui/          托盘、设置窗口、配置、会话控制器
  bin/          LanAudioTray 入口
  cli.rs        命令行解析
  receiver.rs   接收端
  sender.rs     发送端
  output.rs     WASAPI 播放/设备枚举
  volume.rs     运行时音量/静音
  win.rs        Win32 事件、线程、停止信号
assets/         应用图标（.ico 源文件与 PNG 预览）
tests/          UDP 回环、Ctrl+C 集成测试
benches/        重采样基准
reports/        可靠性、性能、截图和原始测量
scripts/        性能/长稳测试脚本
```

---

## 贡献

欢迎 issue 和 pull request。提交前请至少运行：

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

涉及音频路径的改动，请说明是否影响延迟、缓冲深度、设备恢复或流接管，并尽量补充回归测试。不要提交 `target/`、`dist/`、`config.ini` 或本机日志；发布包通过 GitHub Releases 分发。

---

## 更多文档

- [TESTING.md](TESTING.md)：自动化测试、手工验证、`NOT TESTED` 清单
- [CHANGELOG.md](CHANGELOG.md)：版本变更
- [reports/reliability.md](reports/reliability.md)：流接管、线程错误、设备恢复的可靠性记录
- [reports/performance.md](reports/performance.md)：CPU、内存、线程、句柄测量方法与原始结果

## License

[MIT](LICENSE)
