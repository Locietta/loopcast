# loopcast

在 Windows 上把屏幕或某个窗口连同它的声音推到 [LiveKit](https://livekit.io) 房间，观看端直接用浏览器打开 LiveKit Meet 网页即可。为朋友之间自建的直播 / 屏幕共享而写，用来替代 Discord / QQ 的共享屏幕。

*Share a Windows screen or a single window, with that app's audio only, to a LiveKit room. Hardware H.264 (NVENC / AMF / Quick Sync via Media Foundation), WASAPI process loopback, GPUI desktop UI.*

## 和浏览器共享屏幕相比

| | 浏览器（Chrome / Edge） | loopcast |
|---|---|---|
| 共享单个窗口时的声音 | 没有 | 只采集这个程序（及其子进程）的声音 |
| 共享整个屏幕时的声音 | 系统全部声音，语音通话的声音也会被传回去造成回声 | 可以排除浏览器，只传其余声音 |
| 视频编码 | 浏览器决定，屏幕共享默认 1080p 15 帧 | 显卡硬件编码 H.264，1080p30 / 720p60 / 1080p60，几乎不占 CPU |
| 声音质量 | 默认按语音处理（降噪、自动增益） | 48 kHz 立体声，不做语音处理 |

推流的人照常用浏览器进房间语音和看别人；loopcast 以另一个身份（默认「某某 的屏幕」）进入同一个房间，只负责推画面和声音。

## 使用

1. 打开 `loopcast.exe`，确认「服务器」是你们的 LiveKit Meet 地址。
2. 填房间名（或直接用默认的），选择要共享的屏幕或窗口、声音来源和画质。
3. 点「开始共享」，再点「复制观看链接」发给朋友，朋友用浏览器打开即可。

命令行版 `loopcast-cli` 功能相同，另有诊断用的子命令：

```powershell
loopcast-cli list                                    # 列出屏幕、窗口、硬件编码器
loopcast-cli record --window 游戏名 --seconds 5       # 只编码到本地 .h264 文件，不联网
loopcast-cli publish --room abc --window 游戏名 --profile 720p60 --audio app
loopcast-cli watch --room abc                        # 以观众身份进房间，报告实际解码出的帧率和声音
```

`--audio` 可选 `app`（所选窗口的程序）、`system`、`exclude:msedge.exe`、`none`。

## 要求

- Windows 10 2004 或更新（按进程采集声音需要）；无边框采集和限制采集帧率需要 Windows 11。
- 有 H.264 硬件编码器的显卡（NVIDIA GTX 600 以后、AMD、Intel 核显基本都有）。
- 一个 LiveKit 服务器和一个提供 `/api/connection-details` 的 [LiveKit Meet](https://github.com/livekit-examples/meet) 站点，loopcast 从那里拿加入房间的令牌，本身不保存任何密钥。

## 构建

需要 Rust（MSVC 工具链）和 Visual Studio C++ 生成工具。第一次构建会下载 LiveKit 预编译的 libwebrtc。

```powershell
cargo build --release
# target\release\loopcast.exe、target\release\loopcast-cli.exe
```

LiveKit 的 libwebrtc 使用静态 CRT，仓库里的 `.cargo/config.toml` 已经为 MSVC 打开了 `+crt-static`。

## 实现

```
WGC 采集（D3D11 BGRA 纹理）
  → D3D11 视频处理器：缩放 + 转 NV12（BT.601 limited，GPU 上完成）
  → Media Foundation 硬件 H.264 编码器（低延迟、CBR、无 B 帧）
  → LiveKit Rust SDK 预编码直通（NativeVideoSource::new_encoded）
WASAPI 进程环回（包含 / 排除某个进程树）→ 48 kHz 立体声 → Opus（libwebrtc）
```

- 收到 PLI 时强制编码器出关键帧；拥塞控制给出的目标码率直接设置到编码器上。画面静止时会重复上一帧来响应关键帧请求，并每秒补一帧保活。
- 只走内网：启动时清掉 `HTTPS_PROXY` 等环境变量（LiveKit 的信令连接会使用它，但不看 `NO_PROXY`），HTTP 请求也不走系统代理。

| crate | 内容 |
|---|---|
| `crates/core` | 采集、转换、编码、声音、LiveKit 会话 |
| `crates/cli` | `loopcast-cli` |
| `crates/app` | `loopcast`，[GPUI](https://www.gpui.rs) + [GPUI Kit](https://github.com/longbridge/gpui-kit) 界面 |

## 已知问题 / 计划

- 720p60 实测约 55 帧，帧节奏还有待调整。
- 只发一路，不做 simulcast；网络差的观众只能靠降码率。
- 设置还不会保存；没有托盘图标和快捷键。
- 多显卡笔记本上，采集和编码都在编码器所在的显卡上进行，跨卡拷贝的开销未测。

## 许可证

MIT 或 Apache-2.0，任选其一。
