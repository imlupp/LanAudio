# LanAudio V0.2 性能报告

测试日期：2026-12-06
测试机：Ryzen 7 8845H（8 核 16 线程），Windows 11 10.0.26300
构建：Release，`x86_64-pc-windows-msvc`，Rust 1.100.1
测试对象：Receiver（游戏电脑侧）
网络：本机 UDP 回环；发送端 `--tone 440`；接收端 `--volume 0`，避免测试音外放

> 本报告只写实际测量值。没有测到的项目写 `N/A` 或 `NOT TESTED`，不把估计值写成实测结果。

---

## 1. 测量方法

### 1.1 CPU

使用 Windows 进程对象 `TotalProcessorTime` 的前后差 ÷ 墙钟时间：

```
单核占用率 = (CPU1 - CPU0) / 墙钟秒数 × 100%
整机占用率 = 单核占用率 / 逻辑处理器数
```

Windows 的进程 CPU 时间按约 15.6 ms 计时器 tick 更新，因此 60 秒测试的量化误差约 0.026% 单核。所有对比都用相同的 60 秒、相同端口、相同 tone、相同 buffer（60 ms）和同一台机器。

V0.1 基线来自 git tag `v0.1-baseline`，在独立 worktree 中 Release 构建；V0.2 来自当前工作区 Release 构建。两者交替运行，减少系统负载漂移。

### 1.2 内存

- Working Set：`Process.WorkingSet64` / `win::working_set()`。
- Private Bytes：`Process.PrivateMemorySize64` / `PROCESS_MEMORY_COUNTERS.PagefileUsage`。
- 线程数：`Process.Threads.Count`。

### 1.3 唤醒

`--stats` 里的 `wake/s` 由代码内原子计数器统计：

- UDP 线程：每次 `WSAEventSelect` 事件返回计 1 次；
- 播放线程：每次 `WaitForMultipleObjects` 因事件返回计 1 次（超时不计数）；
- 发送端采集线程：同理。

这是应用层事件唤醒，不是 Windows 上下文切换总数。V0.1 没有这组计数器，所以同口径的 V0.1 数字是 `N/A`。

---

## 2. V0.1 vs V0.2

### 2.1 60 秒播放，5 次采样

V0.1 结果（5 次）：0.70、0.62、0.60、0.62、0.78 % 单核；中位数 0.62%，均值 0.664%。
V0.2 结果（5 次，最终构建）：0.73、0.73、0.83、0.52、0.73 % 单核；中位数 0.73%，均值 0.708%。

| 指标 | V0.1 | V0.2 | 变化 |
| --- | ---: | ---: | ---: |
| Receiver 播放 CPU（单核，中位数） | 0.62% | 0.73% | +0.11 个百分点 |
| Receiver 播放 CPU（单核，范围） | 0.60–0.78% | 0.52–0.83% | 重叠 |
| Receiver 播放 CPU（整机 16 逻辑核，中位数） | 0.039% | 0.046% | +0.007 个百分点 |
| Working Set | 11.6 MB | 11.6 MB | 0 |
| Private Bytes | 2.1 MB | 2.1 MB | 0 |
| 线程数 | 8 | 8 | 0 |
| 缓冲欠载（60 s） | 0 | 0 | 0 |
| 缓冲深度 | 53–67 ms | 52–67 ms | 稳定 |

解释：

- 中位数 +0.11 个百分点单核，约等于 60 秒内多 0.066 秒 CPU 时间；在 15.6 ms tick 量化和本机后台噪声下，不能认定为显著回退。
- 绝对占用 0.046% 整机，远低于“整机 1%”的目标。
- V0.2 多了流接管策略、设备事件注册、统计计数器；这些是可靠性/可观测性成本，没有为了压低数字而删掉。
- 早期一次 V0.2 测量出现 1.09% 单核、9 线程的离群值，后续复测未重现；表中使用最终构建的 5 次结果。

原始数据：`reports/benchmark-results/perf-v01-v02-trial1.txt`、`perf-v02-final.txt`。

### 2.2 空闲待机

接收端启动，无发送端，60 秒：

- CPU 时间：0 tick（低于 15.6 ms），即 <0.026% 单核；
- Working Set：11.5 MB；
- Private Bytes：2.1 MB；
- 线程：8；
- `--stats` 事件唤醒：0/s（主线程无统计时 5 秒一次后备检查，约 0.2 次/秒）。

结论：空闲时没有重采样、没有静音包、没有重复打开/销毁设备；UDP socket 保持监听，来包会立即唤醒。

### 2.3 完整本机 loopback 链路（15 秒）

`scripts/measure.ps1 -Seconds 15 -Capture "CABLE Input"`：

- 一个接收端把 440 Hz tone 播到 CABLE Input（`--volume 0.2`）；
- 一个发送端采集 CABLE Input 的 loopback，送到最终接收端；
- 最终接收端在 Realtek 上播放（`--volume 0`）。

结果：最终接收端 0.937% 单核（0.0586% 整机），Working Set 11.7 MB，线程 10；采集发送端 0.521% 单核（0.0326% 整机），Working Set 10.9 MB，线程 6。这个数字比纯 tone 高，因为链路上多了一个接收端和一个采集发送端，最终接收端也多了设备事件/COM 线程；它更接近“发送端真的在采集声卡”的形状，但只有 15 秒，不作为主表数据。

### 2.4 播放统计（60 秒）

最终构建，`--stats` 打开，60 秒：

```
buffer 52–62 ms | ratio -481..+669 ppm | 198–203 pkt/s | 197000–201000 B/s
lost 0 ms | late 0 | dup 0 | old 0 | ign 0 | full 0 | under 0 | resync 0
played 60.5 s | wake 288–297/s
cpu 0.599% of one core (0.0374% of machine)
ws 11.6 MB | private 2.1 MB
```

`--stats` 的 1 Hz 控制台输出本身会带来少量开销；上表的 0.599% 是带统计的值，2.1 的 0.73% 是不带统计的中位数。两者不能直接混用。

---

## 3. 重采样 Benchmark

命令：

```powershell
cargo bench --bench resample
```

最终输出（完整文件 `reports/benchmark-results/resample.txt`）：

| case | ns/output | output frames/s | x realtime |
| --- | ---: | ---: | ---: |
| 48k +0.2 ppm | 26.5 | 37,794,978 | 787.4x |
| 48k -0.2 ppm | 26.5 | 37,744,306 | 786.3x |
| 44.1k → 48k | 26.5 | 37,762,438 | 722.8x |
| 96k → 48k | 26.1 | 38,248,231 | 1593.7x |
| 48k → 96k | 26.9 | 37,190,923 | 387.4x |

`output::encode` float32 stereo 480 帧：117.0 ns/block。

48 kHz 输出时重采样成本：

```
26.5 ns/output × 48000 output/s = 1.272 ms/s
= 0.127% of one core
= 0.008% of a 16-logical-processor machine
```

相对接收端 0.73% 单核的总占用，重采样约占 17%；它不是最大头，且 64-tap sinc 已经提供了 80 dB 阻带和 0.47 截止，44.1/96 kHz 的抗混叠有保障。

### 3.1 被否决的变体

尝试把“先插值 64 个系数，再做两次点积”改成“先做两行点积，再插值结果”：

- 理论上去掉一遍 64 元素插值；
- 实测 29.6 ns/output，比原实现 26.5 ns 慢约 12%；
- 并且 `blocks_of_any_size_give_the_same_output` 逐位一致性测试失败（浮点结合顺序变化）。

结论：**不采用**。原始 Sinc 实现保留，未以降低音质换 CPU。

### 3.2 为什么不做永久 1:1 拷贝

两台声卡即使都标称 48 kHz，实际时钟仍有几十到几百 ppm 偏差。永久 1:1 会让 60 ms 缓冲在几十秒到几分钟内耗尽或溢出。V0.2 仍保留连续可调比率，2 小时 × 5 个偏差的模拟已验证 ratio 收敛、深度有界。

---

## 4. 真实设备播放

12 秒 × 4 个设备，`--volume 0`，tone 输入：

| 设备 | 格式 | under | resync | buffer |
| --- | --- | ---: | ---: | --- |
| Realtek | 48 kHz / 2ch / float32 | 0 | 0 | 53–67 ms |
| NoMachine | 44.1 kHz / 2ch / float32 | 0 | 0 | 53–64 ms |
| Voicemeeter Input | 48 kHz / 8ch / float32 | 0 | 0 | 56–61 ms |
| CABLE Input | 48 kHz / 2ch / float32 | 0 | 0 | 56–67 ms |

这组测试验证了：

- 44.1 kHz 输出重采样；
- 8 声道输出 scratch 扩容；
- `GetCurrentPadding()` 真实可写空间填充；
- 不同设备 period/buffer 大小。

---

## 5. 长时间稳定性

### 5.1 2 小时虚拟时间

`two_hours_at_every_clock_offset_stays_stable`，每个偏差 2 小时，含抖动、0.5% 丢包、每分钟 40 ms 停顿：

| 偏差 | 深度范围（帧） | ratio | under | resync | max step |
| ---: | --- | ---: | ---: | ---: | ---: |
| 0 ppm | 1920–2425 | 1.0000000 | 0 | 0 | 0.00740 |
| +100 ppm | 1710–2661 | 1.0001000 | 0 | 0 | 0.00740 |
| -100 ppm | 1697–2649 | 0.9999000 | 0 | 0 | 0.00740 |
| +500 ppm | 1863–2645 | 1.0005001 | 0 | 0 | 0.00741 |
| -500 ppm | 1712–2597 | 0.9994998 | 0 | 0 | 0.00740 |

结论：没有无限增长/减少，没有周期性丢帧/补帧，ratio 收敛到时钟比。虚拟时间不能替代真实墙钟。

### 5.2 10 分钟真实墙钟

`scripts/soak.ps1 -Seconds 600`，接收端 + tone 发送端，`--volume 0`，`--stats`：

- 墙钟 600 s；
- CPU 0.75% 单核（0.0469% 整机），CPU 时间 4.5 s；
- Working Set 11.8 MB，Private Bytes 2.1 MB；
- 线程 5（结束时；播放期间 8，设备/COM 事件线程会随状态变化）；
- `under 0`、`resync 0`、`lost 0`；
- 缓冲深度 52–62 ms（目标 60 ms）；
- 事件唤醒 290–295/s；
- 最后 `played 602.1 s`，说明计时线没有累积性落后。

这是 10 分钟，不是任务要求的 2 小时。**2 小时真实墙钟 `NOT TESTED`**；游戏运行时的帧时间 `NOT TESTED`。

---

## 6. 线程与调度

- 线程结构未变：主线程 + UDP 接收线程 + WASAPI 播放线程；发送端为主线程 + 采集线程。
- 接收端播放时事件唤醒 288–297/s：约 200/s 来自 UDP，约 95/s 来自 WASAPI 设备事件，少量来自设备变化。
- 空闲时事件唤醒 0/s；主线程无 `--stats` 时 5 秒一次后备检查。
- 播放/采集线程使用 MMCSS `Audio` 工作类，但没有设置最高实时优先级。
- 热路径没有文件、网络控制、控制台 I/O；`say!` 只在状态切换时调用。
- 没有新增高频定时器、忙轮询或每包唤醒。

---

## 7. 结论与限制

- 接收端正常播放约 0.73% 单核 / 0.046% 整机，空闲低于 0.026% 单核，Working Set 11.6 MB，Private Bytes 2.1 MB，达到“整机 CPU 远低于 1%、内存低于 30 MB”的目标。
- 重采样不是主要热点；保留 64-tap sinc，没有为了数字牺牲音质。
- V0.1/V0.2 的 CPU 差异在测量噪声范围内；V0.2 的可靠性修复没有带来可感知的资源回退。
- 真实双机、游戏帧时间、2 小时墙钟和 USB 拔插仍未测试；这些是下一轮实机验收项。
