# LanAudio V0.3 测试与验收说明

本文件记录 **实际执行过的测试**、**可重复执行的命令**，以及 **尚未执行、需要真实硬件/双机环境的项目**。未执行的项目一律标 `NOT TESTED`，不写成通过。

测试日期：2026-12-06。测试机：Ryzen 7 8845H（8 核 16 线程），Windows 11 10.0.26300，Rust 1.100.1 stable `x86_64-pc-windows-msvc`。

V0.3 在 V0.2 基础上增加托盘/设置窗口/运行时音量，并修复三个审阅问题。V0.2 的历史测试记录保留在本文后半部分；V0.3 的新增结果在前半部分。

---

## 0. V0.3 结果摘要

| 项目 | 结果 |
| --- | --- |
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --all-targets -- -D warnings` | PASS |
| `cargo test` | PASS：lib 136 个测试（135 通过，1 个 2h 测试默认 ignored），`tests/localhost.rs` 4，`tests/signals.rs` 2 |
| `cargo build --release --bins` | PASS：`LanAudio.exe`、`LanAudioTray.exe` |
| 新流 seq=200 / seq=1000 / 前 1 秒丢失 | PASS（单元测试） |
| 候选重复包、乱序、回绕、超时、异源 | PASS（单元测试） |
| 接收/发送线程 panic 传播 | PASS（6 个线程错误测试） |
| GUI 启动→停止→再启动 | PASS（10 次连续，最终仍可启动；30 次后资源稳定） |
| 关闭窗口隐藏、托盘左键恢复 | PASS |
| 托盘右键菜单 | PASS（截图 `reports/screenshots/tray-menu.png`） |
| 音量 20%→50%→静音→取消静音，播放不中断 | PASS（状态计时连续） |
| 设备下拉框选择 CABLE Input 并接收 tone | PASS |
| 配置保存/读取/损坏提示 | PASS |
| 高 DPI（150%）窗口 | PASS（截图无重叠） |
| 真实双机、2 小时墙钟、游戏帧时间、USB 拔插 | `NOT TESTED` |

### 0.1 V0.3 新增/修改测试

| 位置 | 测试 | 覆盖 |
| --- | --- | --- |
| `src/buffer/jitter.rs` | `a_new_stream_that_starts_at_two_hundred_takes_over` | 新流从 seq=200 开始 |
| 同上 | `a_new_stream_that_starts_at_one_thousand_takes_over` | 新流从 seq=1000 开始 |
| 同上 | `a_candidate_made_only_of_duplicates_never_takes_over` | 同一包重复三次不接管 |
| 同上 | `a_candidate_counts_reordering_but_not_the_repeated_packet` | 10/10/11/12 |
| 同上 | `a_candidate_accepts_a_small_reorder` | 10/12/11 |
| 同上 | `a_candidate_that_times_out_starts_again` | 候选 2 秒超时 |
| 同上 | `a_candidate_from_another_source_starts_over` | 候选来自不同 SocketAddr |
| 同上 | `a_candidate_survives_sequence_wrap` | 候选序号回绕 |
| `src/receiver.rs` | `a_clean_stop_is_not_an_error` | 正常停止 |
| 同上 | `a_panicking_network_thread_is_an_error` | 网络线程 panic |
| 同上 | `a_panicking_audio_thread_is_an_error` | 音频线程 panic |
| 同上 | `a_worker_error_is_an_error_even_without_a_failure_slot` | 裸 Err |
| 同上 | `a_recorded_business_error_wins_over_a_panic` | 业务错误优先 |
| 同上 | `a_volume_ramp_is_continuous_and_ends_at_the_target` | 音量斜坡连续 |
| 同上 | `a_volume_ramp_can_go_to_silence` | 音量到 0 |
| `src/sender.rs` | `a_panicking_capture_thread_is_an_error` | 发送线程 panic |
| `src/volume.rs` | `a_gain_is_clamped_and_a_bad_one_is_silence` | NaN/Inf/范围 |
| 同上 | `mute_does_not_lose_the_gain` | 静音保留音量 |
| `src/gui/config.rs` | 6 个配置测试 | 默认值、发送配置、坏值、GUI 音量上限、注释、原子替换 |
| `src/output.rs` | `playback_devices()` | 设备枚举，供 GUI 下拉框使用 |

### 0.2 V0.3 GUI 手工测试

在真实运行的 `LanAudioTray.exe` 上执行：

1. 双击启动：出现设置窗口，无控制台窗口；托盘图标和标题栏显示 LanAudio 自定义图标。
2. 接收模式：端口 47160，音量 20%，启动；用 CLI `send --tone 440` 打流；状态从“正在监听”变为“正在接收音频 · 00:11”。
3. 播放中拖动音量 20%→50%：状态计时连续，没有重启、没有新设备打开日志。
4. 勾选静音：复选框变为选中，状态仍“正在接收音频”；取消静音后音量仍是 50%。
5. 关闭窗口：窗口隐藏，进程继续；托盘左键恢复窗口；重复 100 次，Working Set 17.8→17.9 MB，句柄 223→223。
6. 连续启动/停止 30 次：最终状态“未启动”，Working Set 20.4 MB，句柄 266，线程 6；之后不再线性增长。
7. 托盘右键菜单：显示“状态：正在接收音频 / 打开设置 / 停止 / 静音 / 退出”；截图见 `reports/screenshots/tray-menu.png`。
8. 点击“退出”：进程结束，无残留 `LanAudio`/`LanAudioTray` 进程。
9. 模拟 `TaskbarCreated`：窗口收到消息并重新调用 `Shell_NotifyIconW(NIM_ADD)`，进程不崩溃。
10. 发送模式：填 `192.168.1.100:47120`，启动；状态“正在发送 · 00:01”；托盘菜单显示“停止”。
11. 保存配置：程序目录生成 `config.ini`；重启后端口/音量/模式恢复。
12. 损坏配置（`receiver.port=not-a-port`）：启动后状态和提示显示 `配置：line 2: bad port ...; using the default`，程序继续运行。
13. 高 DPI 150%：截图 742×1031，控件无重叠、文字完整。
14. 设备选择：下拉框枚举 8 个播放设备；选择 `CABLE Input (VB-Audio Virtual Cable)` 启动，CLI tone 打流后状态为“正在接收音频 · 00:03”。默认设备路径也已单独验证。

### 0.3 V0.3 性能

30 秒采样，tone，接收音量 0，同一台机器：

| 场景 | CPU 单核 | CPU 整机 | Working Set | Private | 线程 | 句柄 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| V0.3 托盘，窗口显示，接收 | 1.02–1.51% | 0.064–0.094% | 18–20 MB | 3.0–3.2 MB | 10–12 | 268–293 |
| V0.3 托盘，窗口隐藏，接收 | 0.39–0.99% | 0.024–0.062% | 18–20 MB | 3.0–3.1 MB | 9–10 | 267–292 |
| V0.3 托盘，监听无音频 | 0.16–0.70% | 0.010–0.044% | 18–20 MB | 3.0 MB | 9–10 | 267 |
| V0.3 托盘，停止 | 0% | 0% | 17.8–20.1 MB | 2.8 MB | 6–7 | 239–264 |
| V0.3 托盘，发送 | 0.52% | 0.033% | 18–20 MB | 3.0 MB | 8 | 260–287 |
| V0.2 CLI 接收（30 s，对照） | 0.47–0.86% | 0.029–0.054% | 11.6 MB | 2.1 MB | 8–9 | 218 |

CPU 测量是 `TotalProcessorTime` 前后差 ÷ 墙钟；整机按 16 逻辑处理器换算。V0.2/V0.3 CLI 交替测量的范围重叠，差异在噪声内；GUI 隐藏模式与 CLI 同一量级，窗口显示增加约 0.4–0.7 个百分点单核。停止状态在加入文本/按钮/静音框“只在变化时更新”后实测为 0。详见 `reports/performance.md` 和 `reports/benchmark-results/v03-*.txt`。

### 0.4 V0.3 截图

- `reports/screenshots/receiver.png`：接收设置窗口（默认）。
- `reports/screenshots/receiver-running.png`：接收中，20% 音量。
- `reports/screenshots/sender.png`：发送设置窗口。
- `reports/screenshots/tray-menu.png`：托盘右键菜单。
- `reports/screenshots/volume-muted.png`：音量 20% + 静音。

### 0.5 V0.3 未测试

- 真实两台 Windows 电脑、真实有线/Wi-Fi 的连续播放：`NOT TESTED`。
- 2 小时真实墙钟：`NOT TESTED`（V0.2 有 10 分钟墙钟 + 2 小时 × 5 偏差虚拟时间）。
- 游戏 Average FPS、1% Low、P95/P99 frame time：`NOT TESTED`。
- USB 声卡拔插、指定设备运行中消失/恢复：`NOT TESTED`。
- 接收端“正在播放时”默认设备切换：默认切换在 V0.2 测过，V0.3 未单独重跑。
- 音量变化的声学幅度测量：只验证了代码路径、状态连续和静音状态；没有用录音设备测振幅。
- Explorer 真实重启后的托盘图标视觉恢复：只模拟了 `TaskbarCreated` 消息，未重启 Explorer 验证图标。
- 程序目录只读时保存失败的实机验证：代码路径会返回错误并在状态栏提示，未在只读介质上实测。

---

## 1. 自动化检查（V0.2 历史）

在仓库根目录执行：

```powershell
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo build --release
```

本轮结果：

| 命令 | 结果 | 说明 |
| --- | --- | --- |
| `cargo fmt --all -- --check` | PASS | 无格式差异 |
| `cargo clippy --all-targets -- -D warnings` | PASS | 无警告 |
| `cargo test` | PASS | 117 个测试通过，1 个长测试默认忽略 |
| `cargo test --release --lib two_hours_at_every_clock_offset_stays_stable -- --ignored --nocapture` | PASS | 5 个时钟偏差各模拟 2 小时，共 72.79 s |
| `cargo build --release` | PASS | `target/release/LanAudio.exe` |

测试函数总数：118（lib 112，其中 1 个 `#[ignore]`；`tests/localhost.rs` 4；`tests/signals.rs` 2）。原有 97 个 lib 测试全部保留并通过。

### 新增回归测试（本轮）

| 位置 | 测试 | 覆盖 |
| --- | --- | --- |
| `src/buffer/jitter.rs` | `an_old_stream_cannot_take_back_after_a_new_one` | A → B → A 旧延迟包 → B 后续包 |
| 同上 | `reordering_and_duplicates_inside_a_stream_do_not_switch` | 当前流乱序、重复包不切换 |
| 同上 | `a_new_stream_survives_losing_its_first_packets` | 新流前 3 个包丢失仍能接管 |
| 同上 | `a_restart_from_another_port_waits_for_the_old_source_to_go_quiet` | 发送端重启后端口变化 |
| 同上 | `two_senders_cannot_alternate_control` | 两个发送端同时发包，不交替抢占 |
| 同上 | `a_stream_that_was_silent_for_thirty_seconds_comes_back` | 静音 30 秒后恢复 |
| 同上 | `a_sequence_number_wrap_does_not_switch_the_stream` | `u32` 序号回绕 |
| `src/buffer/playback.rs` | `a_thirty_minute_pause_comes_back_at_the_target_depth` | 暂停 30 分钟（虚拟时间）后恢复 |
| 同上 | `a_receiver_that_starts_after_the_sender_catches_up` | 接收端后启动，有界追赶 |
| 同上 | `two_hours_at_every_clock_offset_stays_stable` | 0/±100/±500 ppm，各 2 小时，含丢包、抖动、每分钟 40 ms 停顿 |
| `src/audio/resample.rs` | `a_steady_stream_never_reallocates` | 稳态重采样不增长缓冲区 |
| `src/sender.rs` | `ipv4_targets_take_the_default_port` 等 4 个 | IPv4 默认端口、IPv6 拒绝、坏主机名、方括号端口 |
| `src/cli.rs` | `--from ::1` 拒绝 | 来源过滤只接受 IPv4 |

`two_hours_at_every_clock_offset_stays_stable` 的实际输出（完整文件 `reports/benchmark-results/two-hours.txt`）：

```
+0 ppm: depth 1920..2425, ratio 1.0000000, underruns 0, resyncs 0, max step 0.00740
+100 ppm: depth 1710..2661, ratio 1.0001000, underruns 0, resyncs 0, max step 0.00740
-100 ppm: depth 1697..2649, ratio 0.9999000, underruns 0, resyncs 0, max step 0.00740
+500 ppm: depth 1863..2645, ratio 1.0005001, underruns 0, resyncs 0, max step 0.00741
-500 ppm: depth 1712..2597, ratio 0.9994998, underruns 0, resyncs 0, max step 0.00740
```

深度单位是 48 kHz 帧；目标 60 ms ≈ 2880 帧，正常渲染块 480 帧，所以稳定区间在 2400 附近。

---

## 2. 本机真实设备测试

本机有 Realtek、NoMachine、VB-Audio CABLE、Voicemeeter 等播放端点。接收端使用 `--volume 0`，避免测试音真的从扬声器出来；播放链路仍然完整经过 WASAPI 共享模式。

### 2.1 不同设备/采样率/声道数

命令形状：

```powershell
LanAudio.exe receive --port 47160 --device "Realtek(R) Audio" --volume 0 --stats
LanAudio.exe send --to 127.0.0.1:47160 --tone 440
```

每个组合跑 12 秒，结果：

| 设备 | 设备混音格式 | 结果 |
| --- | --- | --- |
| Realtek(R) Audio | 48 kHz / 2ch / float32 / 22 ms buffer / 480 帧周期 | `under 0`, `resync 0`，buffer 53–67 ms |
| NoMachine Microphone Adapter | 44.1 kHz / 2ch / float32 / 21 ms buffer / 441 帧周期 | `under 0`, `resync 0`，buffer 53–64 ms，ratio 正常 |
| Voicemeeter Input | 48 kHz / 8ch / float32 / 22 ms buffer | `under 0`, `resync 0`，buffer 56–61 ms |
| CABLE Input | 48 kHz / 2ch / float32 / 22 ms buffer | `under 0`, `resync 0`，buffer 56–67 ms |

原始日志在 `reports/benchmark-results/device-matrix/`。这组测试同时覆盖了 44.1 kHz 输出重采样、8 声道输出 scratch 扩容、以及 `GetCurrentPadding()` 填充逻辑。

### 2.2 发送端跟随 Windows 默认播放设备

测试工具：`scripts/set-default-audio.ps1`（通过 COM `IPolicyConfig` 设置当前用户默认播放端点，不需要管理员权限；不是 LanAudio 的一部分）。

步骤：

1. 默认设备设为 Realtek。
2. 启动接收端（显式 `--device "Realtek(R) Audio"`，`--volume 0`）。
3. 启动发送端（不指定 `--device`），此时采集 Realtek。
4. 默认设备切到 CABLE Input。
5. 等待 3 秒，再切回 Realtek。

发送端日志实际出现：

```
capturing "CABLE Input (VB-Audio Virtual Cable)" ...
the playback device changed; opening it again
capturing "扬声器 (Realtek(R) Audio)" ...
the playback device changed; opening it again
capturing "CABLE Input (VB-Audio Virtual Cable)" ...
```

结论：默认模式会跟随默认设备变化，并且每次重建都换新 stream id；接收端能继续接收。PASS。

### 2.3 显式 `--device` 不跟随默认设备

发送端 `--device "CABLE Input"`，随后把默认设备切到 Realtek，再切回 CABLE Input。发送端日志只有一次 `capturing "CABLE Input..."`，没有出现 `the playback device changed`。PASS。

### 2.4 接收端跟随默认播放设备

接收端不指定 `--device`，默认设为 Realtek；运行中切到 CABLE Input，再切回 Realtek。日志：

```
playing on "扬声器 (Realtek(R) Audio)" ...
playing on "CABLE Input (VB-Audio Virtual Cable)" ...
playing on "扬声器 (Realtek(R) Audio)" ...
```

空闲状态下切换，CPU 0%，无报错。PASS。

### 2.5 首次启动设备名错误

```powershell
LanAudio.exe send --to 127.0.0.1:47153 --device "no such device"
LanAudio.exe receive --port 47153 --device "no such device"
```

两端都在约 1 秒内退出，退出码 1，stderr：

```
LanAudio: no device called "no such device"; run `LanAudio devices` to see them
```

这是“首次明显错误”的预期行为。运行中曾经有效的设备消失时不会走这条路径，而是等待恢复（见 2.6）。

### 2.6 设备消失后恢复（指定设备）

`NOT TESTED`。当前测试机没有可安全拔插的 USB 声卡，也没有管理员权限禁用/启用音频端点。代码路径已实现：

- `open_sink`/`open_source` 在 `had_device == true` 时，`NotFound` 不再致命，而是等待设备事件或每秒重试。
- 日志每 10 秒最多一次。
- `Sink` 重建时 `stop` + `reset`，播放器 `suspend`，重采样器 `reset`，输出 scratch 按新设备格式扩容。

建议在真实 USB 声卡上执行：

1. 接收端 `receive --device "USB 耳机"`，发送端持续放音。
2. 拔出 USB 耳机，观察接收端不退出、日志最多每 10 秒一条。
3. 插回，观察自动恢复播放。
4. 对发送端重复同样步骤。

### 2.7 发送端停止/恢复

`scripts/loopback_test.ps1` 启动接收端 + 发送端，杀掉发送端 4 秒后再启动。接收端日志出现：

```
the stream stopped; letting the device go
the stream is playing
```

`under` 在停止时增加 1，恢复后不再增加；`resync 0`。PASS。

---

## 3. 网络与协议测试

自动化测试覆盖：

- 真实 UDP socket 上 300 个包，校验 PCM 与序号（`tests/localhost.rs`）。
- 非法 magic/版本/保留位/长度/CRC/格式/截断包（`src/network/protocol.rs`）。
- 序号回绕、乱序、重复、过大前跳、迟到包（`SeqTracker` + jitter）。
- 网络抖动、丢包、40 ms 突发停顿、不同初始缓冲（playback 测试）。
- 两个发送端、不同源端口、旧流延迟包（jitter 新测试）。

未执行：

- 真实双机有线/Wi-Fi 网络下的丢包/抖动注入（需要第二台机器或可配置的 tc/netem；Windows 本机回环不经过真实网卡）。`NOT TESTED`。
- 防火墙入站规则实际拦截/放行测试。`NOT TESTED`。

### 防火墙

程序不会自动修改防火墙。第一次运行 Windows 可能弹出提示，允许“专用网络”即可。手动放行：

```powershell
netsh advfirewall firewall add rule name="LanAudio" dir=in action=allow protocol=UDP localport=47120
```

端口要和 `--port` 一致；删除规则：

```powershell
netsh advfirewall firewall delete rule name="LanAudio"
```

---

## 4. 测试音与回环链路

最简单的网络/接收端测试：

```powershell
# 接收端
LanAudio.exe receive --port 47120 --volume 0.2 --stats
# 发送端
LanAudio.exe send --to 192.168.1.100:47120 --tone 440
```

`--tone` 不经过发送端声卡，直接生成 440 Hz 正弦波，用来单独验证“UDP → 接收端 → WASAPI 播放”。

如果要验证 **loopback 采集**（发送端真的在采集某块声卡），需要让声音先播到那块声卡上。可以用两个接收端 + 一个发送端搭一条本机链路：

```powershell
# 1) 把测试音播到 CABLE Input
LanAudio.exe receive --port 47149 --device "CABLE Input" --volume 0.2
LanAudio.exe send --to 127.0.0.1:47149 --tone 440

# 2) 发送端采集 CABLE Input 的 loopback，送到真正的接收端
LanAudio.exe receive --port 47150 --device "Realtek(R) Audio" --volume 0.2
LanAudio.exe send --device "CABLE Input" --to 127.0.0.1:47150
```

`scripts/measure.ps1 -Capture "CABLE Input"` 已按这个链路修正：它启动一个播到 CABLE Input 的接收端 + 一个 tone 发送端作为“声源”，再启动被测量的采集发送端和最终接收端。

---

## 5. 性能测试方法

### 5.1 接收端 CPU / 内存

`scripts/measure.ps1`：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\measure.ps1 -Seconds 60
```

它启动接收端和 tone 发送端，测 60 秒接收端 CPU、Working Set、峰值 Working Set、线程数；CPU 以“单核百分比”输出，脚本同时打印逻辑处理器数，便于换算整机占比。

更长的墙钟测试：

```powershell
powershell -ExecutionPolicy Bypass -File scripts\soak.ps1 -Seconds 7200
```

每 60 秒采样一次 Working Set / Private Bytes / 线程数，结束时输出总 CPU 和最后 10 行 `--stats`。本机 10 分钟版本的结果见 `reports/performance.md`；**2 小时墙钟版本 `NOT TESTED`**。

### 5.2 重采样 Benchmark

```powershell
cargo bench --bench resample
```

实际输出保存在 `reports/benchmark-results/resample.txt`。本机结果：

| case | ns/output | output frames/s | x realtime |
| --- | ---: | ---: | ---: |
| 48k +0.2 ppm | 26.5 | 37,794,978 | 787.4x |
| 48k -0.2 ppm | 26.5 | 37,744,306 | 786.3x |
| 44.1k → 48k | 26.5 | 37,762,438 | 722.8x |
| 96k → 48k | 26.1 | 38,248,231 | 1593.7x |
| 48k → 96k | 26.9 | 37,190,923 | 387.4x |

`output::encode` float32 stereo 480 帧：117.0 ns/block。

48 kHz 输出时重采样成本约 `26.5 ns × 48000 = 1.27 ms/s`，即单核 0.127%；相对整机 16 逻辑核约 0.008%。它不是接收端 CPU 的主要来源，因此本轮没有为了“换算法”而牺牲音质或稳定性。

### 5.3 线程唤醒

`--stats` 里的 `wake/s` 是应用层事件唤醒计数（UDP socket 事件 + WASAPI 设备事件），不是 Windows 上下文切换总数。本机播放时 288–297/s，空闲时 0/s；主线程在无统计时 5 秒一次后备检查，约 0.2 次/秒。

V0.1 没有这组计数器，无法给出同口径的 V0.1 数字；V0.1 与 V0.2 的线程结构相同（主线程 + 网络线程 + 播放线程），所以没有把估计值写成实测值。

---

## 6. 游戏帧时间 / 双机验收（NOT TESTED）

以下项目需要第二台 Windows 电脑、真实游戏和至少 2 小时墙钟时间，当前环境无法完成，全部标记 `NOT TESTED`：

- 两台 Windows 电脑通过真实有线局域网连续传输并播放音频。
- 接收端与游戏同时运行，声音正常、无爆音。
- 连续运行至少 2 小时（真实墙钟）。
- 发送端/接收端 USB 声卡拔插、默认设备切换后的自动恢复（发送端默认切换已做，接收端默认切换已做；拔插未做）。
- 实测游戏 Average FPS、1% Low、P95/P99 frame time、CPU 占用。
- Wi-Fi 抖动、跨交换机、VLAN、防火墙实际拦截。

建议的双机测试步骤：

1. 两台机器同一网段，接收端 `ipconfig` 记下 IPv4。
2. 接收端：`LanAudio.exe receive --port 47120 --stats`。
3. 发送端：`LanAudio.exe send --to <接收端IP>:47120 --stats`。
4. 发送端播放 B 站/斗鱼直播 10 分钟，观察接收端 `under`、`resync`、`lost`、`old`、`ign`。
5. 接收端启动游戏，记录 Baseline（不启动 LanAudio）和 LanAudio 两组，各 3 次，每次至少 10 分钟稳定区间；用 PresentMon 或游戏内置 benchmark 记录 Average FPS、1% Low、P95/P99 frame time。
6. 发送端切换默认播放设备（扬声器 → USB 耳机），确认接收端在 1 秒内恢复。
7. 拔插 USB 耳机，确认两端都不退出。
8. 连续运行 2 小时，记录开始/结束 Working Set、Private Bytes、线程数、`under`、`resync`。

在这些项目完成前，不能把“真实双机稳定”“2 小时稳定”“游戏无影响”写成通过。

---

## 7. 结果汇总

| 类别 | 结果 |
| --- | --- |
| 格式 / Clippy / 单元测试 / Release 构建 | PASS |
| 旧流抢占、乱序、重复、丢头包、端口变化、双发送端、序号回绕 | PASS（单元测试） |
| 30 分钟暂停恢复、接收端后启动 | PASS（虚拟时间） |
| 0/±100/±500 ppm × 2 小时虚拟时间 | PASS（0 欠载、0 重同步） |
| IPv4 解析 / IPv6 拒绝 / 错误主机名 | PASS（单元测试） |
| 真实设备 48k/44.1k/8ch 播放 | PASS（各 12 秒，0 欠载） |
| 发送端/接收端默认设备切换 | PASS（本机 COM 切换） |
| 显式设备不跟随默认 | PASS |
| 首次错误设备名 | PASS（清晰报错） |
| 真实双机、游戏帧时间、USB 拔插、2 小时墙钟 | `NOT TESTED` |
