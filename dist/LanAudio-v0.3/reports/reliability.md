# LanAudio 可靠性报告

## V0.3 三项修复与桌面版（2026-12-06）

### 1. 新流初始包大量丢失后无法接管

**原始问题**：`Writer::consider()` 对同源新流要求 `seq <= 64` 且 `frame_pos <= 0.32 s`。如果发送端已经生成新流，但接收端断网 1 秒，恢复时新流 `seq` 可能已经是 200/1000，后续包会被持续当成旧流拒绝。

**修改**：`src/buffer/jitter.rs` 删除 `RESTART_SEQ_LIMIT`/`RESTART_POS_LIMIT` 形状检查；同源候选仍需 30 ms 当前流安静 + 3 个不同且推进的包；退休表从 8 项增到 16 项。异源仍 750 ms 安静 + 1.5 s 保持。

**测试**：`a_new_stream_that_starts_at_two_hundred_takes_over`、`a_new_stream_that_starts_at_one_thousand_takes_over`、`a_new_stream_survives_losing_its_first_packets`（原有）、`an_old_stream_cannot_take_back_after_a_new_one`、`a_restart_from_another_port_waits_for_the_old_source_to_go_quiet`、`a_stream_that_was_silent_for_thirty_seconds_comes_back`。全部 PASS。

**保证**：同源新流只要当前流安静 30 ms、且连续收到 3 个不同推进包，就能接管；旧 stream id 在 16 项退休表内会被拒绝；候选状态固定大小、无锁、无分配。

**边界**：如果旧流已经被挤出 16 项退休表，且它的连续延迟包恰好在当前流安静 30 ms 后到达，仅靠 UDP 头无法与“中途开始的新流”区分。这是无状态协议的歧义；要绝对区分需要会话开始时间/控制包，属于后续协议版本。

### 2. 候选流重复包错误计数

**原始问题**：`candidate.packets = candidate.packets.saturating_add(1)` 对每个数据报加一，同一个包重复三次也能满足 `TAKEOVER_PACKETS = 3`。

**修改**：`Candidate` 增加 `SeqTracker`；`consider()` 对 `Duplicate`/`TooOld` 不加票、不刷新 `last_seen`；`InOrder`/`Advanced`/`Reordered` 才加票；候选 `started`/`last_seen` 都受 2 秒超时约束；来源地址变化时重新开始。

**测试**：`a_candidate_made_only_of_duplicates_never_takes_over`、`a_candidate_counts_reordering_but_not_the_repeated_packet`（10/10/11/12）、`a_candidate_accepts_a_small_reorder`（10/12/11）、`a_candidate_that_times_out_starts_again`、`a_candidate_from_another_source_starts_over`、`a_candidate_survives_sequence_wrap`。全部 PASS。

**保证**：重复包不能投票，也不能延长候选寿命；合理乱序仍能推进；正常流的丢包/乱序处理未改动。

### 3. 工作线程 panic 被吞掉

**原始问题**：`receiver::run()` 使用 `let _ = udp.join(); let _ = render.join();`，只检查 `failure.take()`；任一工作线程 panic 而业务错误槽为空时，主线程仍可能返回 `Ok(())`。

**修改**：`src/receiver.rs` 新增 `finish_workers()`/`join_worker()`/`panic_message()`，两个 join 都检查；业务错误优先，其次 panic/裸 `Err`；`StopOnDrop` 在工作线程 panic 展开时设置停止事件，普通错误由 worker 自己设置；另一个线程和主线程不会被留在 5 秒后备等待；`udp_thread()` 返回 `Result`，socket 关闭/接收错误会记录并停止。`src/sender.rs` 同样新增 `join_worker()`，capture 线程 panic 变成可读错误。

**测试**：`a_clean_stop_is_not_an_error`、`a_panicking_network_thread_is_an_error`、`a_panicking_audio_thread_is_an_error`、`a_worker_error_is_an_error_even_without_a_failure_slot`、`a_recorded_business_error_wins_over_a_panic`、`a_panicking_capture_thread_is_an_error`。全部 PASS。

**保证**：CLI 异常退出返回非零；GUI `Engine::poll()` 把错误放进状态栏并显示窗口；正常停止仍返回 0；不使用 `catch_unwind` 隐藏异常；主线程不会永久等待已终止的工作线程（`is_finished` + join）；worker 正常返回但未被要求停止时也返回错误，不再静默退出 0。

### 4. 桌面版生命周期

- 每次 GUI 启动创建独立 `SessionStop`，不复制 CLI 的进程级 `Stop` 静态状态；支持启动→停止→再启动。
- 关闭设置窗口只隐藏；`WM_DESTROY`/退出才停止引擎、删除托盘图标、释放字体/画刷。
- 工作线程完成 `PostMessage(WM_APP+2)`，UI 用 `Engine::poll()` join；窗口隐藏时不做 1 秒 UI 轮询。
- 启动/停止 30 次后资源稳定在约 20.4 MB / 266 句柄；没有继续线性增长。
- 托盘 `NIM_ADD`/`NIM_SETVERSION`/`NIM_DELETE` 成对；`TaskbarCreated` 重新添加；退出后无残留进程。

---

## V0.2 可靠性报告（历史）

测试日期：2026-12-06
测试机：Ryzen 7 8845H（8 核 16 线程），Windows 11 10.0.26300
构建：Release，`x86_64-pc-windows-msvc`，Rust 1.100.1
网络：本机 UDP 回环（`127.0.0.1`），未经过真实网卡
音频：Realtek 48 kHz/2ch、NoMachine 44.1 kHz/2ch、VB-Audio CABLE 48 kHz/2ch、Voicemeeter 48 kHz/8ch

> 本报告只记录实际执行过的测试。需要真实双机、USB 拔插或 2 小时墙钟的项目明确标为 `NOT TESTED`。

---

## 1. 测试范围

| 编号 | 用例 | 类型 | 结果 |
| --- | --- | --- | --- |
| R1 | A → B → A 旧延迟包 → B 后续包 | 单元测试 | PASS |
| R2 | 当前流内部乱序 | 单元测试 | PASS |
| R3 | 当前流内部重复包 | 单元测试 | PASS |
| R4 | 新流前几个包丢失 | 单元测试 | PASS |
| R5 | 发送端重启后源端口变化 | 单元测试 | PASS |
| R6 | 发送端静音 30 秒后恢复 | 单元测试 | PASS |
| R7 | 两个发送端同时向同一端口发送 | 单元测试 | PASS |
| R8 | 当前流 `u32` 序号回绕 | 单元测试 | PASS |
| R9 | 暂停 30 分钟后恢复 | 虚拟时间 | PASS |
| R10 | 接收端先启动/后启动 | 虚拟时间 | PASS |
| R11 | 0/±100/±500 ppm × 2 小时虚拟时间 | 虚拟时间 | PASS |
| R12 | IPv4 解析、IPv6 拒绝、坏主机名 | 单元测试 | PASS |
| R13 | 首次错误设备名 | 实机 | PASS |
| R14 | 发送端跟随默认设备 | 实机 COM 切换 | PASS |
| R15 | 显式设备不跟随默认设备 | 实机 COM 切换 | PASS |
| R16 | 接收端跟随默认设备 | 实机 COM 切换 | PASS |
| R17 | 44.1 kHz / 8ch 设备播放 | 实机 12 s | PASS |
| R18 | 发送端停止/恢复 | 实机 8 s | PASS |
| R19 | USB 声卡拔插 | 实机 | `NOT TESTED` |
| R20 | 指定设备消失后恢复 | 实机 | `NOT TESTED` |
| R21 | 真实双机有线/Wi-Fi | 双机 | `NOT TESTED` |
| R22 | 连续运行 2 小时墙钟 | 实机 | `NOT TESTED`（10 分钟已跑，见 performance.md） |
| R23 | 游戏帧时间 | 双机 + 游戏 | `NOT TESTED` |

---

## 2. 流接管策略

### 2.1 实现

`src/buffer/jitter.rs` 的 `Writer` 保存：

- 当前 stream id、当前源地址、最后接受时间；
- 一个候选流（固定 1 个）；
- 固定 8 项已退休流表；
- 最近一次异源接管时间。

规则：

1. 同 id + 同源：直接进入 `accept()`，乱序/重复/序号回绕由 `SeqTracker` 处理，绝不切换。
2. 同源新 id：必须至少 3 个候选包，当前流安静 ≥30 ms；首包必须是“重启形状”（序号 ≤64 且帧位置 ≤64 包），候选建立后后续包可以继续增长。
3. 异源新 id：必须至少 3 个候选包，当前流安静 ≥750 ms，且不在 1.5 s 防抢占保持期内。
4. 已退休 id：直接丢弃，计 `rx_old_stream`。
5. 候选未达标：计 `rx_ignored_source`，不写缓冲。
6. 接管时 `begin()` 清空环形缓冲、重置序号跟踪、epoch +1，播放器在下一个 block 看到新 epoch 并重新预缓冲。

没有每包堆分配，没有锁，退休表固定 8 项。

### 2.2 关键测试证据

`an_old_stream_cannot_take_back_after_a_new_one`：

- A 流 seq 0/1 建立时间线；
- B 流前 3 个包在 30 ms 安静期前到达，epoch 不变；
- 第 4 个 B 包触发接管，epoch +1；
- 旧 A 包 seq 2 到达，`old == 1`，epoch 不变；
- B seq 4 到达，frontier 继续前进，读出的 480 帧与 B 的内容逐帧一致。

`a_new_stream_survives_losing_its_first_packets`：

- 旧流 A 活跃；
- 新流 B 从 seq 3 开始（前 3 个包丢失）；
- B 的 seq 3/4/5 到达后接管，epoch +1；
- 新时间线从 seq 5 的帧位置开始，读出的 240 帧与 B 内容逐帧一致。

`two_senders_cannot_alternate_control`：

- A、B 两个源地址同时连续发 200 ms；
- epoch 始终为 1，`rx_ignored_source > 30`；
- A 停止后 B 在 750 ms 安静期后只接管一次；
- A 的旧包到达后 `old == 1`，epoch 不再变化。

`a_sequence_number_wrap_does_not_switch_the_stream`：

- seq `u32::MAX-1, u32::MAX, 0, 1`；
- epoch 1，duplicates 0，frontier 960。

### 2.3 限制

- 退休表只有 8 项。一个非常古老的流 id 被挤出表后，如果它的延迟包恰好是“重启形状”（序号 ≤64、帧位置 ≤0.32 s），理论上仍可能成为候选；需要连续 3 个这样的包且当前流安静 30 ms 才能接管。正常网络延迟下不会出现。
- 两个发送端同时播放时，默认策略是“先到者持有，后来者等当前源安静 750 ms 再接管”，不是混音。这符合“同一时刻只有一个有效发送源”的要求。

---

## 3. 设备恢复

### 3.1 发送端

`src/sender.rs`：

- `watch_devices()` 注册 `DeviceEventCallbacks`：默认设备、设备状态、设备移除。回调只 `SetEvent`。
- `Source::still_current(wanted)`：
  - 默认模式：当前默认设备 id == 本流 id；
  - 显式模式：按 id 找到设备；
  - 两种模式都要求 `DeviceState::Active` 且混音格式未变。
- 通知事件唤醒采集线程；只有 `still_current == false` 才重建。无关设备通知不会重建。
- 5 秒后备检查，防止通知丢失。
- `open_source(..., had_device)`：
  - 首次 `NoSuchDevice` 直接报错；
  - 运行中设备消失/打开失败则等待，日志每 10 秒一条。
- 重建时 `sender.restart()` 新 stream id。

实测：

- 默认 Realtek → CABLE Input → Realtek：日志出现两次 `the playback device changed; opening it again`，并分别捕获到新设备。PASS。
- 显式 `--device "CABLE Input"`，默认设备切走再切回：日志没有重建。PASS。
- 首次 `--device "no such device"`：约 1 秒内退出码 1，stderr 清晰。PASS。

### 3.2 接收端

`src/receiver.rs`：

- `open_sink(..., had_device)` 与发送端同样的“首次错误 vs 运行中消失”策略。
- `device_ok()` 检查 id、`Active`、混音格式；默认模式跟随默认设备。
- `reopen()`：
  1. `sink.stop()` + `sink.reset()`；
  2. `player.suspend()`；
  3. 打开新设备（等待/重试）；
  4. `player.set_rate(new_rate)`，即使采样率相同也重置重采样器；
  5. 按新设备 `channels × kind.bytes()` 扩容输出 scratch；
  6. 替换 `Sink`。
- `Sink` 的 `render` 字段先于 `client` 声明，`Drop` 时 `stop_stream`。
- `Render` 的 `DeviceEventRegistration` 第一个声明，先于事件释放。

实测：

- 接收端默认模式，Realtek → CABLE Input → Realtek：日志分别 `playing on ...`，无错误。PASS。
- 设备切换在空闲状态完成，CPU 0%。播放中的默认切换未单独跑（需要发送端持续放音并切换；建议双机/手动补测）。

### 3.3 未测试

- USB 声卡拔插：当前机器没有可安全拔插的 USB 声卡，且无管理员权限禁用端点。`NOT TESTED`。
- 指定设备消失后恢复：同上。`NOT TESTED`。
- 设备采样率变化：代码按混音格式比较会触发重建，但没有可安全修改端点格式的工具。`NOT TESTED`。

---

## 4. WASAPI 播放缓冲

V0.1：

```rust
let mut left = self.sink.free()?.min(self.sink.period) as usize;
```

V0.2：

```rust
fn prefill(&mut self) -> Result<(), output::Error> {
    self.fill_up_to(Some(self.sink.period))
}
fn fill(&mut self) -> Result<(), output::Error> {
    self.fill_up_to(None)
}
```

依据：WASAPI 事件驱动共享模式的事件只保证“至少有一个 period 的可写空间”，不保证“只有一个 period”。线程被调度延迟时 `GetCurrentPadding()` 会显示多个 period 的空间；只写一个 period 会让设备继续欠载。启动前只预填一个 period，避免把整个设备缓冲加进延迟。

实测：

| 设备 | 格式 | 12 s 结果 |
| --- | --- | --- |
| Realtek | 48 kHz / 2ch / float32 / 22 ms buffer / 480 帧 period | under 0, resync 0, buffer 53–67 ms |
| NoMachine | 44.1 kHz / 2ch / float32 / 21 ms buffer / 441 帧 period | under 0, resync 0, buffer 53–64 ms |
| Voicemeeter Input | 48 kHz / 8ch / float32 / 22 ms buffer | under 0, resync 0, buffer 56–61 ms |
| CABLE Input | 48 kHz / 2ch / float32 / 22 ms buffer | under 0, resync 0, buffer 56–67 ms |

限制：只测了 12 秒稳定播放，没有在真实游戏负载/高 DPC 延迟下测。`NOT TESTED`。

---

## 5. 网络与统计

- `rx_bytes` 只在 `udp_thread` 解码成功后按 `recv_from` 的 `len` 加一次，包含 32 字节头。`Writer` 不再加字节。`tests/localhost.rs` 断言直接写 `Writer` 时 `rx_bytes == 0`。
- 发送端 200 pkt/s 时 `--stats` 显示约 198400 B/s（992 × 200），与协议一致。
- 无效包、来源过滤、旧流、非当前源、重复、乱序、迟到、窗口外、欠载、重同步、设备重建、有效播放时间都有独立计数器。
- 统计默认关闭；`--stats` 打开后 1 Hz 输出，不参与播放决策。
- 统计里的 `wake/s` 是应用层事件唤醒，不是 Windows 上下文切换总数。

---

## 6. 长时间模拟

`two_hours_at_every_clock_offset_stays_stable`（`#[ignore]`，显式运行）：

- 0、+100、-100、+500、-500 ppm；
- 每个 2 小时虚拟时间；
- 网络抖动 `spread = 96` 帧、丢包率 0.005、每分钟一次 40 ms 停顿；
- 结果：全部 `underruns 0`、`resyncs 0`，深度在 1697–2661 帧之间，ratio 收敛到 1+offset（误差 <5e-5），最大样本步进 0.0074（无爆音）。

注意：这是虚拟时间 + 模拟网络，不等于真实双机 2 小时。真实墙钟 10 分钟已跑（见 `performance.md`），2 小时墙钟 `NOT TESTED`。

---

## 7. 结论

- P0 的旧流抢占、发送端默认设备跟随、接收端默认设备恢复均已实现并有测试/实测证据。
- P1 的 WASAPI 填充、IPv4 解析、统计口径、设备重建路径已实现；不同设备/采样率实测 0 欠载。
- 仍需真实硬件/双机补测的项目已逐项列出，未写成通过。
