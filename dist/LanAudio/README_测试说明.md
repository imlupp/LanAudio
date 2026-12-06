# LanAudio 测试说明

本文件说明**测了什么、怎么测的、结果是什么、什么没测**。

一句话结论：单元/集成测试 102 个全部通过；在本机用 VB-Audio Virtual Cable 搭出"采集 → UDP → 播放"的完整链路，连续 61 秒零欠载、零丢包、零重同步，接收端占用 0.60 % 单核 / 11.6 MB。**真实双机、游戏帧时间、端到端延迟未实测**（只有一台机器，无法验证）。

---

## 1. 环境

| 项 | 值 |
| --- | --- |
| CPU | AMD Ryzen 7 8845H（8 核 16 线程） |
| 内存 | 32 GB |
| 系统 | Windows 11，10.0.26300 |
| 工具链 | Rust 1.100.1 stable，`x86_64-pc-windows-msvc`，edition 2024 |
| 依赖 | wasapi 0.28.0、windows 0.62.2 |
| 声卡 | Realtek（默认，48 kHz 2ch Float32）、VB-Audio Virtual Cable（"CABLE Input"，48 kHz 2ch Float32）、Voicemeeter 系列、NVIDIA / AMD HDMI |

---

## 2. 怎么跑

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

单独跑某个测试：

```bash
cargo test --lib buffer::playback::it_plays_the_tone_and_keeps_its_depth -- --nocapture
```

实测脚本（需要真实的播放设备，会在 `scripts/` 下生成日志，不会安装任何东西）：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\loopback_test.ps1     # 断流 / 空闲 / 自动恢复
powershell -ExecutionPolicy Bypass -File scripts\measure.ps1 -Seconds 60
powershell -ExecutionPolicy Bypass -File scripts\measure.ps1 -Seconds 45 -Capture "CABLE Input"
```

---

## 3. 自动化测试清单

`cargo test` 共 **103** 个：97 个单元测试 + 4 个本机 socket 集成测试 + 2 个真实进程 Ctrl+C 测试。

### 3.1 协议 `network::protocol`（14）

| 测试 | 覆盖 |
| --- | --- |
| 编解码往返、头部字段、负载内容 | 一个包编码后解码，字段与样本逐个相等 |
| 序号回绕、乱序、重复、过旧 | `SeqTracker` 在 2^32 边界处的判定 |
| 长度/魔数/版本/保留位/CRC 错误 | 每一类坏包都被拒绝且原因正确 |
| 截断包、超长包、负载长度不是帧整数倍 | 拒绝，不 panic |
| CRC 覆盖头部与负载 | 改任意一个字节都被发现 |

### 3.2 抖动缓冲 `buffer::jitter`（11）

| 测试 | 覆盖 |
| --- | --- |
| 顺序写入、读出 | 数据与位置一致 |
| 乱序到达后填回原来的位置 | 迟到的包落进它自己的洞，不留重复、不留错位 |
| 过旧 / 超前 / 重复包 | 分别计入 `late` / `full` / `dup`，不破坏已有数据 |
| 丢包留下空洞 | 缺失区间读出来是静音，且 `lost_frames` 精确（不把乱序算成丢包） |
| stream id 变化 | 换流后重新开始，旧流的数据不会混进来 |
| 两个线程同时读写 2 万个包 | 读到的每一帧都等于写入的值，检查过的帧 + 空洞 + 跳过的帧 = 总帧数 |

### 3.3 播放与缓冲控制 `buffer::playback`（14）

| 测试 | 覆盖 |
| --- | --- |
| 攒够目标深度才出声 | 之前输出静音，之后淡入 |
| 稳定播放时深度与音高 | 深度保持在 2400 ± 1 包（480 帧一块），音高偏差 < 150 ppm，逐样本比对正弦 |
| 发送端停掉再回来 | 先淡出到静音，回来后从"当前 − 目标深度"重新开始，只欠载一次，不会重播旧音频 |
| 长时间停顿 | 停顿后输出静音，恢复时是**新**音频而不是几秒前的旧音频 |
| 1 秒没有数据进入空闲 | `is_idle()` 为真（接收端据此释放设备） |
| 换一个发送端 | 跟随新 stream id，不卡住 |
| 卡顿后一次性追平 | 深度回到目标，不残留延迟 |
| 丢包 | 只留下静音空隙，不会错位、不会爆音 |
| 发送端时钟偏差 ±300 ppm | 5 分钟内深度保持在目标附近，音高跟随时钟 |
| 小缓冲块（160 帧） | 与 480 帧块行为一致 |
| 设备采样率 44.1 kHz / 96 kHz | 重采样比率按设备换算，深度与音高仍正确 |
| 播放中设备换采样率 | 暂停 → 换率 → 继续，不欠载 |
| **5 分钟漂移 + 抖动 + 丢包 + 每分钟一次 40 ms 停顿** | 0 欠载、0 重同步、深度不越界、音高误差 < 50 ppm（虚拟时间，实际跑 0.6 s） |
| 音量增益 | 输出按增益缩放并限幅 |

### 3.4 重采样 `audio::resample`（18）

多相 Kaiser 窗 sinc（64 抽头 64 相）的频响、阻带衰减、直流增益、边界连续性、`feed` 的输出数量与 `frames_needed` 一致、44.1k/96k/48k 各比率下的正弦保真与谐波失真。

### 3.5 格式转换 `audio::format`（11）

Float32 / Int16 / Int24（打包 3 字节）/ Int32 / Int8 解码（含 ±满量程、符号扩展、NaN/Inf 当 0）；单声道两边都给；5.1 下混（丢 LFE、按掩码折叠、归一化不削波）；掩码与声道数不符时退回按声道顺序；8 kHz–384 kHz 转换到 48 kHz；超过新奈奎斯特频率的成分不折叠回来；任意块长都不越界。

### 3.6 播放设备 `output`（6）

float / int16 / int32 编码与限幅；单声道设备得到两声道混合；多声道设备的其余声道写 0；设备周期换算成帧数（48k / 44.1k / 0 / 负数）；混音格式选择（float32→Float、16bit→Int16、24/32bit→Int32、16 声道→不支持）。

### 3.7 Windows 封装 `win`（5）

自动重置事件；`WaitForMultipleObjects` 返回正确的下标；`WSAEventSelect` 在有数据报时唤醒；`Stop` 通过事件唤醒等待者；进程自身 CPU 时间与工作集可读。

### 3.8 命令行 `cli`（11）

`send` 必须有 `--to`；默认值（47120 / 60 ms / 1.0 音量）；`--name=value` 写法；数值范围（端口非 0、音量 0–2、缓冲 20–150、音调 1–20000 Hz）；非法命令与非法选项报错；`devices` / `--help` / `--version` 不带选项；帮助文本包含每个命令。

### 3.9 集成测试 `tests/localhost.rs`（4）

| 测试 | 覆盖 |
| --- | --- |
| `packets_cross_a_real_socket_and_come_out_the_same` | 真的两个 UDP socket 在 127.0.0.1 上发 300 个包（100 Hz 正弦），解码后写进抖动缓冲再读出来，逐样本比对；接收计数与包数一致 |
| `the_binary_explains_itself` | `--help` 有输出、退出码 0 |
| `the_binary_refuses_what_it_cannot_do` | `send` 缺 `--to` 时退出码 2 且提示里带 `--to` |
| `the_binary_lists_the_devices_it_could_use` | `devices` 能列出设备（没有设备时跳过） |

### 3.10 中断测试 `tests/signals.rs`（2）
启动真实进程（自己的进程组），1.5–2.5 秒后发 `CTRL_BREAK_EVENT`（与用户按 Ctrl+C 走同一条处理路径），要求 5 秒内退出且**退出码为 0**。发送端用 `--tone` 不依赖声卡；接收端在没有播放设备的机器上自动跳过。

### 3.11 输出宏 `say`（1）

`LanAudio devices | head` 这类用法会在管道关闭后让 `println!` panic（`os error 232`），换成忽略写入错误的 `say!` / `say_raw!` 后不再 panic，退出码为 0。

---

## 4. 实机链路验证

只有一台电脑，所以用 VB-Audio Virtual Cable 造出"两台机器"的形状：

```
tone/receiver → CABLE Input（虚拟播放设备）
                      ↓ loopback 采集
                 sender → UDP 127.0.0.1 → receiver → Realtek 播放
```

### 4.1 完整链路 61 秒

四个进程：接收端（CABLE Input，播放测试音）→ 采集发送端（CABLE Input loopback）→ 接收端（默认设备，`--stats`）。

| 指标 | 结果 |
| --- | --- |
| 采集发送端 | 200 pkt/s、约 198 kB/s、`errors 0`、`muted 0`，全程 61 s |
| 接收端缓冲深度 | 53–67 ms（目标 60 ms） |
| `lost / late / dup / full / under / resync` | 0 / 0 / 0 / 0 / 0 / 0（61 秒全程） |
| 接收端 ratio | 稳定在 ±700 ppm 以内（初始预缓冲后收敛） |
| 接收端内存 | 11.7 MB |

### 4.2 断流、空闲、自动恢复（`scripts/loopback_test.ps1`）

接收端 `--port 47130 --stats`，发送端 `--tone 440`，8 秒后杀掉发送端，4 秒后重启：

```
[   8.1 s] buffer  63 ms | ... | under 0 | resync 0 | cpu 0.0% | mem 11.6 MB
[   9.1 s] buffer   7 ms | ... | under 1 | resync 0      ← 缓冲耗尽，欠载 1 次
the stream stopped; letting the device go                ← 释放音频设备
[  10.1 s] ... 0 pkt/s                                   ← 空闲，几乎不占 CPU
the stream is playing                                    ← 发送端回来，自动恢复
[  13.1 s] buffer  60 ms | ... | under 1 | resync 0      ← 重新预缓冲到目标深度
[  14.1 s] buffer  60 ms | ... | under 1 | resync 0
```

结论：断流后只欠载一次，之后进入空闲并释放设备；发送端回来时自动重新预缓冲并继续，`under` 不再增长，`resync` 始终为 0。

### 4.3 Ctrl+C

`tests/signals.rs` 用真实进程验证过：发送端和接收端在收到 Ctrl+Break 后 5 秒内以退出码 0 结束（设备与 socket 都关闭）。

---

## 5. 资源测量

方法：`TotalProcessorTime` 在 60 秒窗口前后的差 ÷ 墙钟时间，得到"占一个核的百分比"；工作集取 `WorkingSet64`；同一台机器上同时跑接收端与发送端。

| 进程 | CPU（单核） | 占整机（16 逻辑核） | 工作集 | 线程 |
| --- | --- | --- | --- | --- |
| 接收端（`receive`，60 s） | 0.599 % | 0.037 % | 11.6 MB | 8 |
| 发送端（`--tone`，15 s） | 0.833 % | 0.052 % | 6.9 MB | 2 |
| 发送端（采集 loopback，61 s，`--stats` 采样均值） | 0.487 % | 0.030 % | 10.8 MB | 6 |
| 接收端（同上，`--stats` 采样均值） | 0.582 % | 0.036 % | 11.7 MB | 8 |

对照目标：接收端 CPU < 1 %（整机）、工作集 < 30 MB。实测 0.037 % 与 11.6 MB，**达标**。延迟目标 50–120 ms 由 `--buffer-ms 60` 决定（60 ms 缓冲 + 设备周期 10 ms + 网络 RTT），本机回环下缓冲深度实测 53–67 ms；真实双机端到端延迟未实测。

---

## 6. 未实测（明确标注）

- **真实两台电脑之间的端到端延迟**：只有一台机器，无法测。缓冲深度（60 ms 目标）是延迟的主要成分，但不能直接等同于"听到声音的延迟"。
- **游戏帧时间（frametime）影响**：没有在游戏运行时测。可以确认的是接收端只占 0.037 % 整机 CPU、11.6 MB、8 个线程、每秒约 100 次渲染唤醒 + 200 次网络唤醒，且热路径没有堆分配和锁。
- **真实声卡驱动差异**：只在 Realtek 与 VB-Audio 虚拟设备上验证过；其他驱动（尤其 ASIO 独占、部分 USB 声卡）未验证。
- **Wi-Fi 抖动、跨交换机、VLAN**：本机回环不经过真实网络。
- **长时间（> 1 小时）实机运行**：实机链路只跑了 61 秒；5 分钟漂移测试是虚拟时间的算法验证，不是实机 5 小时。

---

## 7. 排障

| 现象 | 原因 / 处理 |
| --- | --- |
| 接收端一直 `buffer 0 ms` | 没收到包：检查发送端 IP/端口、防火墙 UDP 入站、`--from` 是否写错 |
| `no device called "..."` | 名称不匹配：用 `LanAudio devices` 复制 ID，或用名称中不含歧义的一段 |
| `"..." matches N devices` | 名称太短，匹配到多个设备：给更长的名字或直接给 ID |
| 发送端打印 `the audio is silent; not sending` | 该设备当前没有声音（或采集到的是静音），属正常行为；有声音后自动继续 |
| 接收端反复 `the stream is playing` / `stopped` | 发送端静音门与网络抖动叠加：确认发送端确实在放声音；否则把 `--buffer-ms` 调大 |
| `under` 持续增长 | 缓冲太小或网络抖动大：把 `--buffer-ms` 提到 80–100 |
| `lost` 持续增长 | 真的丢包（Wi-Fi 拥塞、带宽不足）：优先有线，或降低其他流量 |
| 接收端报 `cannot open a playback device` | 设备被独占或被拔掉；程序每秒重试，插回后自动恢复 |
| 构建时 `os error 5` | 有旧的 `LanAudio.exe` 还在运行：先结束它再 `cargo build` |
