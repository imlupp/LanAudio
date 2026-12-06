# Benchmark 原始输出

本目录只保存实际运行得到的输出，不包含估计值。

| 文件 | 内容 |
| --- | --- |
| `resample.txt` | `cargo bench --bench resample` 最终输出（保留的 64-tap sinc） |
| `resample-rejected-dot2.txt` | 被否决的“两行点积再插值”变体，26.5 → 29.6 ns/output，未采用 |
| `two-hours.txt` | 0/±100/±500 ppm × 2 小时虚拟时间测试输出 |
| `receiver-60s-stats.txt` | 接收端 60 秒 `--stats` 输出（buffer、wake、CPU、内存） |
| `perf-v01-v02-trial1.txt` | 第一轮 V0.1/V0.2 交替 60 秒采样 |
| `perf-v02-final.txt` | 最终构建 V0.2 5 次 60 秒采样 + V0.1 2 次对照 |
| `device-matrix/` | Realtek 48k、NoMachine 44.1k、Voicemeeter 8ch、CABLE 48k 的 12 秒接收端日志 |
| `device-switch/` | 发送端/接收端默认设备切换、显式设备不跟随默认设备的日志 |
| `v03-gui-perf-30s.txt` | V0.3 托盘接收端窗口显示/隐藏/空闲/停止/发送 30 秒采样 |
| `v03-gui-perf-all.txt` | V0.3 托盘三次 30 秒采样（含 20 秒预跑） |
| `v03-cli-perf.txt` | V0.2/V0.3 CLI 交替 20–30 秒对照 |

测试机：Ryzen 7 8845H，Windows 11 10.0.26300，Release 构建。
