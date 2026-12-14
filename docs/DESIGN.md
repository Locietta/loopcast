# loopcast 设计与路线图

Windows 客户端默认使用 EasyTier P2P 房间。需要网页互通时可切换到 LiveKit。两种传输共享房间状态、采集、编码、播放和界面。

## P2P 房间（2026-12-14）

- `core/src/p2p/network.rs` 识别已启用的 EasyTier IPv4 网卡。信令监听和主动连接绑定该地址，只接受同子网的单播成员。WebRTC 不配置外部 STUN/TURN，只交换与信令地址一致的 host 候选。默认使用 UDP，双方均支持时也交换被动 TCP 候选。EasyTier 的实际直连与中继状态从可选的 CLI 查询。
- `wire.rs` 为每个新房间生成 32 字节随机密钥。每条连接交换随机挑战后，以房间密钥和有序挑战派生双向独立密钥。带长度上限的控制消息用 ChaCha20-Poly1305 保护，每个方向有独立的递增序号。邀请持有者可再次邀请其他人，昵称不代表已验证的身份。
- `mod.rs` 管理监听、入房和成员介绍。新加入者从邀请人取得已连接成员的地址并逐个连接。每人都能签发指向自己的邀请，创建者退出无需选主。初始邀请在邀请人离线后失效。语音通道建立后才确认入房、通知其他成员。已入房的成员断线后由原主动连接方按 2、4、8、16、30 秒间隔重试，连续在线 30 秒后重置次数。重新连上后只恢复语音和房间状态，需手动重新观看。聊天通过成员间的 TCP 连接传输，等待接收确认，移除中途离开的成员，超时反馈到发送者。
- `link.rs` 和 `rtc.rs` 为每对成员建立一条双向语音连接，以监听地址排序决定 offer 方。观看请求另建单向 WebRTC 连接，独立承载画面和可选的设备声音。每个连接单独保存最新观看意愿，聊天队列满时也能取消。画面协商独立于语音和心跳，失败或取消时释放对应的连接。
- 共享 H.264 编码器向各订阅者分发同一帧，合并关键帧请求。P2P 上行预算默认 12 Mbps，预留 10% 网络开销、每位远端成员 128 kbps 语音和每位观众 160 kbps 可选设备声音。剩余预算按观众平分，结合画质上限与未暂停观众中最低的目标码率调节编码。每路最低预算按 64 kbps 计算，硬件编码器有自己的下限。零观众时仅按预览频率采样，不提交编码。重新观看时请求关键帧。
- `room/mesh.rs` 将 P2P 事件映射到现有房间状态，复用语音混音器、回声处理、音量设置和视频解码。P2P 邀请不会写入配置。Windows 链接关联需用户在设置中主动启用，链接只预填加入页。

以下为 LiveKit 模式与两个模式共用的媒体、界面设计。

平台：Windows 10 2004+ / Windows 11（x64）。Rust + gpui（`gpui-kit 0.13` / `gpui-component 0.13`）。

界面交互以 [DESIGN.md](../DESIGN.md) 为准。

## 1. 功能清单（v0.2 目标）

| 区域 | 功能 | 备注 |
|---|---|---|
| 房间 | 输入房间名和昵称加入；断线自动重连并在界面显示；离开 | 令牌来自 Meet `/api/connection-details` |
| 房间 | 参与者列表：昵称、说话高亮、麦克风静音/耳机静音图标、正在直播标记、连接质量 | 浏览器用户同样显示 |
| 语音 | 麦克风采集 + WebRTC APM（回声消除/降噪/自动增益） | `libwebrtc::native::apm` |
| 语音 | 语音激活（阈值可调，带电平表）/ 常开 | |
| 语音 | 麦克风静音、耳机静音（同时关闭麦克风）；全局快捷键 | |
| 语音 | 输入/输出设备选择，热切换 | |
| 语音 | 每人音量（0–200%），其直播声音单独音量 | 按昵称记住 |
| 语音 | 进出房间、开关麦、开关直播的提示音 | 内置合成，不带外部文件 |
| 直播 | 选择屏幕/窗口，带缩略图的选择器 | |
| 直播 | 画质预设 720p30/720p60/1080p30/1080p60/原始分辨率，码率可调 | |
| 直播 | 声音：被共享应用 / 整个系统（排除 loopcast 自身，避免把别人的语音回传）/ 无 | 进程环回 |
| 直播 | 本地预览、实时统计（fps / 码率 / 分辨率） | |
| 直播 | 被共享窗口关闭时自动停止 | |
| 观看 | 别人开播后出现"直播"卡片，**点了才订阅**（同 Discord，省带宽） | `auto_subscribe = false`，语音轨自动订阅 |
| 观看 | 网格 / 聚焦单路 / 全屏 / 弹出独立窗口 | |
| 聊天 | 房间文字聊天，与 Meet 网页聊天互通 | 用 Meet 当前版本的话题 |
| 外壳 | 设置持久化（`%APPDATA%\loopcast\config.toml`） | |
| 外壳 | 托盘图标（麦克风静音/耳机静音/离开/退出），单实例，日志文件 | |
| 发布 | GitHub Actions 构建 Windows 发布包（zip） | |

不做（暂定）：摄像头、录制、端到端加密、macOS/Linux。

不能做：simulcast。PreEncoded 直通编码器只支持单层 L1T1（`passthrough_video_encoder.cpp`），开启 simulcast 会走 `SimulcastEncoderAdapter` 并失败；弱网靠拥塞控制驱动编码器码率。

## 2. 身份模型

与 Discord 一致：**一个用户 = 一个 LiveKit 参与者**。麦克风（`Microphone`）、直播画面（`Screenshare`）、直播声音（`ScreenshareAudio`）都是同一参与者的轨道。Meet 给的身份是 `<昵称>__<随机>`，显示用 `participant.name()`。

本地状态（耳机静音等浏览器没有的概念）通过参与者 attributes 广播，键名前缀 `loopcast.`，例如 `loopcast.deafened = "1"`。

## 3. 架构

```
crates/
  core/            loopcast-core（与 UI 无关，可被 CLI 复用）
    room.rs        RoomClient：连接/重连、状态快照、命令处理、聊天          [WP-room]
    settings.rs    配置结构（契约）与读写                                  [WP-shell]
    voice/         VoiceEngine：麦克风 + APM + 门限 + 混音播放 + 提示音 [WP-voice]
    share.rs       ScreenShare：在已加入的房间里发布直播；缩略图            [WP-share]
    video.rs capture.rs convert.rs encoder.rs h264.rs sources.rs gpu.rs    [WP-share]
    audio.rs       进程环回采集                                            [WP-share]（WP-voice 可只读复用）
    view.rs        FrameMailbox（已定稿）+ RemoteVideo 远端解码             [WP-view]
    session.rs     旧的"独立推流参与者"实现，CLI publish 仍在用；WP-room 落地后删除
  app/             loopcast（gpui）
    src/video_view.rs   显示 FrameMailbox 的 gpui 元素/视图                 [WP-view]
    src/shell.rs        托盘、全局快捷键、单实例、日志                      [WP-shell]
    其余               主界面、设置界面                                    [WP-room]
  cli/             loopcast-cli：诊断/无界面使用；各 WP 可加自己的子命令
```

线程模型：

- UI 线程（gpui）只持有 `RoomClient` 句柄，发 `Command`、收 `Event` + 读状态快照。
- `RoomClient` 跑在 app 拥有的 tokio 运行时上（多线程，2–4 个 worker）。
- 视频采集/编码、音频采集/播放各有专用 OS 线程；不得阻塞 tokio worker。
- 解码后的画面经 `FrameMailbox`（单槽、覆盖写）交给 UI；`set_waker` 回调里只做"通知 UI 重绘"。

## 4. 接口约定（契约）

契约以代码为准：`crates/core/src/voice/mod.rs`、`share.rs`、`view.rs` 中的公开签名。规则：

- 实现方可以加私有字段/私有函数/额外的公开 API；**改动已有公开签名必须在报告里说明理由**，由编排者合并时统一调整调用方。
- `view.rs` 中 `VideoFrame` / `FrameMailbox` 已实现，视为定稿。
- 所有 `todo!()` 都要被替换掉；不得留下会在正常路径 panic 的代码。

`RoomClient`（WP-room 设计）至少要覆盖：加入/离开、麦克风静音/耳机静音、开始/停止直播（`ShareOptions`）、观看/取消观看某人的直播（返回 `RemoteVideo`）、设置某人音量、发聊天、更新语音配置；事件含连接状态变化、参与者快照、聊天消息、直播开始/结束、错误。

## 5. 已核实的 SDK 事实（顾问审阅，2026-12-11）

源码位置：`$CARGO_HOME/registry/src/index.crates.io-*/{livekit-0.13.0,libwebrtc-0.5.0,webrtc-sys-0.4.0,gpui-pre-0.3.16,gpui-pre-d3d11-0.3.16}`。

- **远端音频不会自动播放**：Windows 上 `AdmProxy` 默认是 `SyntheticAudioDevice`（空泵）。必须自己用 WASAPI 渲染 `NativeAudioStream`；**不要**调用 `PlatformAudio::new()`，否则会双重播放/抢设备。
- **APM**：`livekit::webrtc::native::apm::AudioProcessingModule`（AEC3/AGC2/HPF/NS），方法都是 `&mut self`，只接受 10 ms 块。渲染线程把混音后的 10 ms 块经无锁环形缓冲交给采集线程，采集线程先 `process_reverse_stream` 再 `process_stream`，并 `set_stream_delay_ms(采集缓冲+渲染缓冲)`。`NativeAudioSource` 的 `AudioSourceOptions` 全部置 false（APM 在外部做）。
- **`NativeAudioSource::capture_frame`** 在 `queue_size_ms == 0` 时同步完成，可以在 WASAPI 线程里直接 `block_on`/poll。
- **静音**：门限 只送静音帧；用户显式麦克风静音/耳机静音时 `RoomClient` 还要 `LocalTrackPublication::mute()`，浏览器端才会显示静音图标。
- **只在观看时订阅 `ScreenshareAudio`**；`Microphone` 自动订阅。
- **重连**：完全重连后 SDK 会重新发布本地轨道，SID 改变；持有 `LocalTrack` 而不是 SID。Meet 令牌 TTL 5 分钟，SDK 重连失败后要重新取令牌再进房。
- **画面渲染**：gpui 在 Windows 上没有 `surface()`；按 Zed 的做法每帧一个 `Arc<RenderImage>`，保留当前+上一帧，`window.drop_image` 释放更早的帧。>512 px 的图像走独立纹理，每帧上传一次。Windows 版 webrtc 只有软件解码；网格里多路时用 `set_video_quality`/`update_video_dimensions` 降低订阅分辨率。
- **像素格式陷阱**：gpui/`B8G8R8A8_UNORM` 要的字节序是 `[B,G,R,A]`，对应 libwebrtc 的 `VideoFormatType::ARGB`（libyuv 命名），**不是** `BGRA`。
- **聊天**：Meet（`@livekit/components` 2.9）用 Text Stream，话题 `lk.chat`：发 `send_text(text, topic="lk.chat")`，收 `RoomEvent::TextStreamOpened` 中 `topic == "lk.chat"`。不要用 `send_chat_message`，忽略旧的 `lk-chat-topic` 数据包。
- **attributes**：Meet 签发的令牌没有 `canUpdateOwnMetadata`，`set_attributes` 会被拒。编排者会给服务器上的 Meet 补丁加上该权限；客户端在被拒时只记警告、功能降级，不得报错退出。

## 6. 工作包（早期开发分工，现已结束）

| WP | 负责 | 分支 | 拥有的文件 |
|---|---|---|---|
| WP-voice | astra | `wp/voice` | `core/src/voice/**`，cli `voice-test` 子命令 |
| WP-share | astra | `wp/share` | `share.rs video.rs capture.rs convert.rs encoder.rs h264.rs sources.rs gpu.rs audio.rs`，cli `publish/record/list` |
| WP-view | Opus | `wp/view` | `core/src/view.rs`（RemoteVideo 部分）、`app/src/video_view.rs`、`app/examples/viewer.rs`、cli `watch` |
| WP-room | Opus | `wp/room` | `core/src/room.rs`、`app/**`（除 `video_view.rs`、`shell*`） |
| WP-shell | astra | `wp/shell` | `core/src/settings.rs`（实现；结构体是契约）、`app/src/shell.rs`（可拆成 `app/src/shell/`）、`.github/`、发布打包 |

共享文件（`Cargo.toml`、`Cargo.lock`、`lib.rs`、`README.md`）：只做追加式改动（加依赖、加 `pub mod`），冲突由编排者合并时处理。

## 7. 开发约定

- 构建：`cargo build --workspace`；必须保留 `.cargo/config.toml` 的 `+crt-static`（libwebrtc 预编译为 /MT）。首次全量构建约 5–6 分钟。
- 提交前运行 `pwsh -NoProfile -File scripts/dev.ps1 verify`，各项检查见 [开发检查](../README.md#开发检查2026-12-13)。
- 测试服务器：Meet 地址通过环境变量 `LOOPCAST_MEET_URL` 提供（不要写进仓库）。测试房间名用 `loopcast-dev-<wp>-*`，不要进入其他房间。**不要打印或记录参与者令牌。**
- 启动时必须调用 `clear_proxy_env()`（LiveKit 会读 `HTTPS_PROXY` 但不认 `NO_PROXY`）和 `sources::enable_dpi_awareness()`。
- 代码注释与标识符用英文；用户可见文案用简体中文。
- 日志：`log` crate；默认过滤 `info,libwebrtc=off,livekit=warn`。
