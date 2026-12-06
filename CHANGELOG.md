# Changelog

## V0.3 — 2026-12-06

轻量桌面版：三项可靠性修复、Win32 托盘与原生设置窗口、运行时音量/静音、可选本地配置。音频架构仍是 V0.2 的两线程 + 有界环形缓冲 + PI 时钟补偿，没有重写 WASAPI、Jitter Buffer、Drift Controller 或 Resampler。

### 可靠性

- **新流在初始包大量丢失后仍能接管**（`src/buffer/jitter.rs`）
  - 删除“同源新流 seq ≤ 64 / frame_pos ≤ 0.32 s”的限制；该限制会把从中途开始接收的新流当成旧流。
  - 同源新流仍需当前流安静 30 ms，并贡献 3 个**不同**且序号推进的包；异源仍需 750 ms 安静和 1.5 s 防抢占保持。
  - 退休表从 8 项增到 16 项，接管后旧 stream id 的延迟包被拒绝。
  - 新增 seq=200、seq=1000、1 秒初始丢失、双发送端、换端口、静音 30 秒等回归测试。
  - 明确边界：若一个已被挤出 16 项退休表的旧流，恰好以连续包在安静期到达，仅靠 UDP 头无法与“中途开始的新流”区分；这是无状态协议不可消除的歧义。

- **候选流去重**（`src/buffer/jitter.rs`）
  - `Candidate` 增加 `SeqTracker`；重复/过旧序号不增加票数，也不刷新候选存活时间。
  - 小范围乱序仍计为不同包；序号回绕由 `SeqTracker` 处理。
  - 候选超时 2 秒；候选来源地址变化时重新开始。
  - 新增重复三次、10/10/11/12、10/12/11、回绕、超时、异源候选测试。

- **工作线程异常传播**（`src/receiver.rs`、`src/sender.rs`、`src/win.rs`）
  - 接收端 `finish_workers()` 正确处理 `JoinHandle::join()` 的 panic；网络线程和音频线程 panic 都变成 `Err`。
  - 已记录的业务错误优先于 panic 文本，避免覆盖更具体的原因。
  - `StopOnDrop` 在工作线程 panic 展开时设置停止事件；普通错误由 worker 自己设置停止事件；另一个线程和主线程不会被留在 5 秒后备等待里。
  - 如果 worker 正常返回但没有任何停止请求，CLI 现在返回错误（`stopped without being asked to`），不再静默退出码 0。
  - `udp_thread()` 现在返回 `Result`；socket 关闭、非 `WouldBlock` 接收错误都会记录并停止。
  - 发送端同样把 capture 线程 panic 变成可读错误；新增 `join_worker()` 测试。
  - 新增 6 个接收端/发送端线程错误测试，覆盖正常停止、网络 panic、音频 panic、裸 `Err`、业务错误优先。

### 桌面版

- 新增 `LanAudioTray.exe`（`#![windows_subsystem = "windows"]`）与 `LanAudio.exe` 两个入口，共享同一个 `lanaudio` library；托盘不启动 CLI 子进程。
- 新增 LanAudio 应用图标：`assets/LanAudio.ico` 由 `scripts/make_icon.py` 生成，`build.rs` + `winres` 编译进两个 EXE；窗口标题栏和托盘共用，不再使用 Windows 默认应用图标。
- 原生 Win32：`CreateWindowExW`、`GetMessageW`/`DispatchMessageW`、`Shell_NotifyIconW`、`TrackPopupMenu`、Edit/ComboBox/Button/Trackbar。
- 托盘：左键/双击打开设置，右键菜单显示状态、打开设置、启动/停止、静音、退出；关闭窗口隐藏到托盘；`NIM_SETVERSION` 使用 `NOTIFYICON_VERSION_4`；`TaskbarCreated` 重新添加图标；退出 `NIM_DELETE`。
- 设置窗口：接收/发送模式、监听端口、目标 IP/端口、播放/采集设备、接收缓冲、音量 0–100%、静音、启动/停止、状态。
- `EngineController`：每次启动创建独立 `SessionStop`，支持启动→停止→再启动；窗口隐藏不停止音频；工作线程完成后 `PostMessage(WM_APP+2)` 通知 UI，不轮询。
- 运行时音量：`VolumeControl` 用 `AtomicU32` 保存合法 `f32` 增益、`AtomicBool` 保存静音；音频线程每块读取；10 ms 线性增益斜坡；不重建 WASAPI、不重置 Jitter Buffer。
- 配置：程序目录 `config.ini`，只在“保存设置”时写入；临时文件 + `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`；无配置文件、配置损坏、目录只读都可运行。
- 新增 `reports/screenshots/`：真实运行的 Receiver、Sender、托盘菜单、静音音量界面。

### 性能

- V0.3 GUI 接收端（窗口隐藏）30 秒实测约 0.47–0.99% 单核、18–20 MB Working Set；窗口显示约 1.15–1.51% 单核。详见 `reports/performance.md`。
- 隐藏窗口后停止 1 秒 UI 定时器；状态文本/按钮/静音框只在变化时更新；停止状态 CPU 实测为 0。
- 未新增音频线程、未引入 GPU/WebView/Electron/Tauri，未改变游戏电脑系统主音量。

## V0.2 — 2026-12-06

可靠性修复、游戏电脑资源占用优化与正式性能验收。保留 V0.1 的两线程 + 有界环形缓冲 + 基于缓冲深度的 PI 时钟补偿架构，没有重写。

### 可靠性

- **旧音频流不再抢回新流**（`src/buffer/jitter.rs`）
  - `Writer` 新增 `started`、`source`、`last_seen`、`candidate`、`retired[8]`、`last_takeover`。
  - 同源新流需要至少 3 个包 + 当前流安静 30 ms；异源新流需要 750 ms 安静；异源接管后有 1.5 s 防抢占保持。
  - 被替换的 8 个 stream id 进入固定退休表，旧延迟包计入 `rx_old_stream` 并丢弃。
  - 同源新流如果序号/帧位置已超过 64 包 / 0.32 s，视为旧流。
  - 接收线程改用 `Writer::push_from(header, payload, source_addr)`；`push()` 保留给已经决定归属的直接调用/测试。
  - 新增 7 个回归测试：A→B→A 旧延迟包、流内乱序/重复、新流丢头包、发送端换端口、双发送端、静音 30 秒、`u32` 序号回绕。

- **发送端跟随 Windows 默认播放设备**（`src/sender.rs`）
  - 新增 `watch_devices()`：`DeviceEventCallbacks` 监听默认设备、设备状态、设备移除；回调只 `SetEvent`，不做 COM 重建。
  - 默认模式 `Source::still_current()` 比较默认设备 id、`Active` 状态和混音格式；显式 `--device` 只比较该设备。
  - `open_source()` 增加 `had_device`：首次设备名错误立即报错；运行中曾有效的设备消失时等待恢复。
  - 设备通知唤醒 + 5 秒后备检查，无忙轮询；错误日志每 10 秒最多一条。
  - `Source` 字段按“capture 先于 client”释放，并 `Drop` 时 `stop_stream`。
  - 设备切换后 `sender.restart()` 生成新 stream id，接收端重新预缓冲。

- **接收端设备恢复**（`src/receiver.rs`、`src/output.rs`）
  - `open_sink()` 增加 `had_device`：启动时设备名错误报错；运行中设备消失/默认设备改变时等待或重建。
  - `device_ok()` 同时检查设备 id、`Active` 状态和混音格式；默认模式跟随默认设备。
  - `reopen()` 先 `stop` + `reset` 旧流、`Playback::suspend()`，再按新设备采样率重建；输出 scratch 按新设备声道/格式扩容。
  - `Playback::set_rate()` 即使采样率相同也 `resampler.reset()`，防止旧设备残留样本被播到新设备。
  - `Sink` 字段改为 `render` 先于 `client`，并 `Drop` 时 `stop_stream`；`DeviceEventRegistration` 在 `Render` 中第一个声明，先于事件释放。
  - 重试日志每 10 秒一条。

- **WASAPI 播放缓冲填充**（`src/receiver.rs`）
  - 启动前 `prefill()` 只填一个 device period，避免把整个设备缓冲加进延迟。
  - 设备事件后 `fill()` 按 `GetCurrentPadding()` 的真实可写空间写满，按 `MAX_BLOCK` 分块；不再 `min(period)` 限制。
  - 保留有界块、零分配、事件驱动；设备事件异常最多等 1 秒。
  - 在 Realtek 48k/2ch、NoMachine 44.1k/2ch、Voicemeeter 48k/8ch、CABLE 48k/2ch 上实测 0 欠载。

- **IPv4 地址解析与错误报告**（`src/sender.rs`、`src/cli.rs`）
  - `resolve()` 只返回 IPv4；双栈主机名选 IPv4；只有 IPv6 时明确报错；DNS 失败包含主机名。
  - `--from` 拒绝 IPv6。
  - `Sender` 把 `WouldBlock` 计为 `tx_dropped`，其他发送错误计为 `tx_send_errors`，最多每 10 秒打印一次；成功发送后清除错误节流。

- **统计口径**（`src/stats.rs`、`src/receiver.rs`、`src/buffer/jitter.rs`、`src/win.rs`）
  - `rx_bytes` 只由接收线程按完整 LanAudio 数据报（含 32 字节头）累加一次；`Writer` 不再加字节。
  - 新增 `rx_datagrams`、`rx_accepted`、`rx_old_stream`、`rx_ignored_source`、`played_frames`、`render_wakeups`、`udp_wakeups`、`capture_wakeups`、`tx_dropped`。
  - `--stats` 增加 `old`、`ign`、`played`、`wake/s`、单核/整机两种 CPU、Working Set、Private Bytes。
  - `win::memory_usage()` 返回 Working Set / Peak / Private Bytes。
  - 无 `--stats` 时主线程改为 5 秒后备检查，减少空闲唤醒。

- **静音、暂停与恢复状态机**
  - 新增 30 分钟虚拟暂停测试、接收端后启动测试。
  - 保留原有淡入淡出、空闲挂起、静音门逻辑，未重写。

### 性能

- 保留 64-tap / 64-phase Kaiser 窗 sinc 重采样器。
- 新增 `benches/resample.rs` 和 `[[bench]]`，可复现测量重采样与输出编码。
- 评估了“先做两行点积再插值”的变体：本机从约 26.5 ns/输出帧变成约 29.6 ns/输出帧，且破坏块长无关的逐位一致性测试，**未采用**。
- 新增 2 小时 × 5 个时钟偏差的虚拟时间回归（默认 `#[ignore]`，显式运行）：0 欠载、0 重同步。
- 新增 `scripts/soak.ps1`、`scripts/set-default-audio.ps1`，修正 `scripts/measure.ps1` 的 loopback 采集链路。

### 文档 / 交付

- 版本号 `0.1.0` → `0.2.0`。
- 新增 `TESTING.md`、`CHANGELOG.md`、`reports/reliability.md`、`reports/performance.md`、`reports/benchmark-results/`。
- `README.md` 更新 V0.2 行为、统计字段、资源占用和已知限制。
- 新增 V0.2 绿色交付目录（发布包，现由 GitHub Releases 分发）。

### 兼容性

- 协议版本仍为 1，线格式未变；V0.1 发送端可以与 V0.2 接收端互操作，反之亦然。
- CLI 主要参数保持兼容；新增的行为是默认设备跟随和更严格的 IPv4 错误提示。
- 不新增任何第三方运行时依赖，仍为单 exe。

### 已知未完成

- 真实双机、游戏帧时间、USB 声卡拔插、指定设备消失后恢复、2 小时墙钟连续运行：`NOT TESTED`，需要硬件/双机环境。
