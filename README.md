# loopcast

自建 [LiveKit](https://livekit.io) 上的语音频道 + 屏幕直播桌面客户端（Windows）。为朋友之间开黑、看直播、开远程会议而写，用来替代 Discord / QQ 的语音和共享屏幕；与浏览器端 [LiveKit Meet](https://github.com/livekit-examples/meet) 互通。

*Discord-style voice channels and Go Live screen sharing on your own LiveKit server. Rust + GPUI, hardware H.264 (NVENC / AMF / Quick Sync via Media Foundation), WebRTC audio processing, WASAPI per-process loopback.*

## 功能

- **语音**：回声消除 / 降噪 / 自动增益（WebRTC APM）；自由麦（阈值可调、带电平表）/ 按键说话 / 常开；静音、闭麦；麦克风测试；输入输出设备选择与热切换；每人音量 0–200%（按昵称记住）；进出房间、开关麦等提示音。
- **直播**：带缩略图的屏幕 / 窗口选择；720p30 / 720p60 / 1080p30 / 1080p60 / 原始分辨率（最高 1440p60）；显卡硬件编码，几乎不占 CPU；声音可选「被共享的程序」或「整个系统」——两种都不会把别人的语音再传回去；本地预览和实时帧率 / 码率；被共享窗口关闭时自动停止。
- **观看**：点开播的人的卡片才订阅（省带宽）；网格自动铺满舞台、聚焦、全屏；弹出窗口无边框，拖动画面即可移动，缩放时锁定画面比例（没有黑边），鼠标悬停显示置顶 / 统计 / 全屏 / 关闭；对方结束直播时窗口提示「直播已结束」；小窗口自动降低解码输出分辨率。
- **房间**：参与者列表（说话高亮、静音 / 闭麦、直播中、连接质量）；文字聊天（与网页 Meet 的聊天互通，发送失败可重试）；断线自动重连（有横幅提示），必要时换新令牌重新进房；邀请链接一键复制，粘贴到加入页的任意一栏都能识别；按键说话模式下底栏显示要按的键，真正在发送时才变绿；麦克风 / 扬声器出问题时常驻提示。
- **桌面**：自绘深色标题栏（支持 Windows 11 贴靠布局）、托盘图标（第一次关窗时提示）、全局快捷键（按键说话在全屏游戏里也有效，支持鼠标侧键）、单实例、设置自动保存（`%APPDATA%\loopcast\config.toml`）、日志（`%LOCALAPPDATA%\loopcast\logs`）。

浏览器用户用 Meet 网页进同一个房间即可互相听到、看到。

## 使用

1. 打开 `loopcast.exe`，第一次填写服务器（你们的 LiveKit Meet 地址）、昵称和房间名，回车或点「加入」。也可以直接粘贴别人发来的邀请链接。
2. 底栏：左边是自己的状态和设置；中间是麦克风 / 闭麦 / 共享屏幕；右边是邀请 / 聊天 / 离开。
3. 快捷键在「设置 → 快捷键」里绑定。

命令行版 `loopcast-cli` 用于诊断和无界面推流：

```powershell
loopcast-cli list                                    # 列出屏幕、窗口、硬件编码器
loopcast-cli thumbs out\                             # 把所有窗口的缩略图存成 PNG
loopcast-cli record --window 游戏名 --seconds 5       # 只编码到本地 .h264 文件，不联网
loopcast-cli publish --room abc --window 游戏名 --profile 720p60 --audio app
loopcast-cli watch --room abc                        # 以观众身份进房间，报告解码帧率和声音
loopcast-cli voice-test --local                      # 麦克风自测
```

Meet 地址用 `--meet` 或环境变量 `LOOPCAST_MEET_URL` 指定。

## 要求

- Windows 10 2004 或更新（按进程采集声音需要）；无边框采集需要 Windows 11。
- 有 H.264 硬件编码器的显卡（NVIDIA GTX 600 以后、AMD、Intel 核显基本都有）。
- 一个 LiveKit 服务器和一个提供 `/api/connection-details` 的 LiveKit Meet 站点。loopcast 从那里拿令牌，本身不保存任何密钥。令牌需要带 `canUpdateOwnMetadata` 才能广播闭麦状态（没有也能用，只是别人看不到闭麦图标）。

## 构建

需要 Rust（MSVC 工具链）和 Visual Studio C++ 生成工具。第一次构建会下载 LiveKit 预编译的 libwebrtc，约 6 分钟。

```powershell
cargo build --release
# target\release\loopcast.exe、target\release\loopcast-cli.exe
```

LiveKit 的 libwebrtc 使用静态 CRT，仓库里的 `.cargo/config.toml` 已经为 MSVC 打开了 `+crt-static`。推送 `v*` 标签时 GitHub Actions 会打包 zip 发布。

## 实现

```
直播：WGC 采集 → D3D11 视频处理器缩放并转 NV12 → Media Foundation 硬件 H.264（低延迟、CBR、无 B 帧）
      → LiveKit Rust SDK 预编码直通（NativeVideoSource::new_encoded）
      WASAPI 进程环回（包含 / 排除进程树）→ Opus
语音：WASAPI 麦克风 → WebRTC APM（AEC3 / NS / AGC2，参考信号来自自己的混音输出）→ 门限 / PTT → Opus
      远端 NativeAudioStream → 抖动缓冲 + 重采样 + 每人增益 + 限幅 → WASAPI 输出
观看：libwebrtc 软件解码 → I420 转 BGRA（只转最新一帧）→ GPUI RenderImage
```

设计、接口约定和已核实的 SDK 细节见 [docs/DESIGN.md](docs/DESIGN.md)。

| crate | 内容 |
|---|---|
| `crates/core` | 采集、编码、语音引擎、远端解码、房间客户端（`RoomClient`）、设置 |
| `crates/cli` | `loopcast-cli` |
| `crates/app` | `loopcast`，[GPUI](https://www.gpui.rs) + [GPUI Kit](https://github.com/longbridge/gpui-kit) 界面 |

## 已知限制

- 只发一路画质（预编码直通不支持 simulcast），网络差的观众靠拥塞控制降码率。
- Windows 版 libwebrtc 只有软件 H.264 解码，同时看多路 1080p60 会比较吃 CPU。
- 只支持 Windows；没有摄像头。
- 回声消除、物理拔插设备、独占全屏游戏里的按键说话、弹出窗口的拖动 / 缩放手感还需要更多实机验证。

## 许可证

MIT 或 Apache-2.0，任选其一。
