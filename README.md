# loopcast

Windows 语音和屏幕共享客户端。朋友在同一个 [EasyTier](https://www.easytier.cn/) 内网时，可以用 P2P 房间直接通话和看直播。需要浏览器用户加入时，切换到自建 [LiveKit](https://livekit.io) 房间，与 [LiveKit Meet](https://github.com/livekit-examples/meet) 互通。

*Voice chat and on-demand screen sharing over EasyTier or a self-hosted LiveKit server. Rust + GPUI, hardware H.264, WebRTC, WASAPI per-process audio.*

## 功能

- **语音**支持语音激活和常开，可调阈值、输入增益、回声消除、降噪及自动增益。支持麦克风自测和设备热切换。
- **共享**可选屏幕或窗口，支持 720p、1080p 的 30 / 60 帧预设及原始分辨率（最高 1440p60）。使用显卡硬件编码，所选窗口关闭时自动停止。
- **观看**支持网格、聚焦、全屏和无边框独立窗口。只订阅主动观看的直播。独立窗口可拖动画面移动，缩放时保持比例，悬停显示置顶、统计和全屏等控件。
- **房间**支持邀请链接、文字聊天、断线重试和托盘驻留。LiveKit 房间支持网页端。

## 使用

### 安装与更新（2026-12-14）

- **便携版**　从 [GitHub Releases](https://github.com/Locietta/loopcast/releases/latest) 下载 Windows x64 ZIP，解压到单独、可写的文件夹，双击 `loopcast.exe`。旧版和 RC2 用户请先从托盘退出，再手动下载一次。程序未签名，可用 `Get-FileHash 文件名.zip -Algorithm SHA256` 核对发布页上的 SHA-256。
- **自动更新**　便携版启动时及之后每六小时检查稳定版，下载后核对 GitHub 返回的 SHA-256，完全退出时安装。停留在托盘时不会安装。离开房间后也可点标题栏的「重启更新」。在「设置 → 常规」可关闭自动更新或手动检查。上一个程序保留为 `.loopcast-previous.exe`。
- **Scoop**　首次使用执行 `scoop bucket add sniffer https://github.com/Locietta/sniffer`，再执行 `scoop install sniffer/loopcast`。此版本由 Scoop 管理，退出后用 `scoop update loopcast` 更新。
- **迁移**　设置在程序目录的 `config/config.toml`，最近五次运行日志在 `logs/`。首次启动时，若本地没有配置，会从 `%APPDATA%\loopcast\config.toml` 复制有效的旧配置，保留原件。换目录时可一起复制 `config/`。Scoop 升级保留这两个目录。分享给朋友时请直接发发布页链接，避免带上个人配置和日志。

### 选择房间

- **EasyTier（默认，P2P）**　双方先连接 EasyTier，确保 Windows 中有名称包含 EasyTier 的虚拟网卡，且 IPv4 地址在同一子网。仅有 SOCKS5 代理无法使用此模式。填写昵称，房间名可留空，点「创建房间」。点「复制邀请链接」，把链接私发给朋友。同名新建会创建独立房间。
- **加入 P2P**　将 `loopcast://` 邀请粘贴到「邀请链接或新房间名」，确认昵称和麦克风状态，再点加入。可选「设置 → 常规 → P2P 邀请链接 → 用 Loopcast 打开」，允许 Windows 在点击链接时打开加入页。移动程序后需重新关联。链接含入房密钥，请勿公开。客户端不会将它写入最近房间。
- **邀请人离开**　已互连的其他成员可继续通话、聊天和共享。原链接指向邀请人的客户端，离开后请让任一在线成员重新复制链接。所有人离开后房间结束。
- **LiveKit**　选择 LiveKit，粘贴 Meet 邀请，或填写服务器地址和房间。已有的服务器与最近房间记录保留在此模式下。两种房间独立，不能互通。

P2P 无需专用媒体服务器。EasyTier 打洞失败时仍可能走中继。成员旁的「直连」「中继」来自 `easytier-cli.exe -o json peer`。可把该程序放在 Loopcast 旁边、加入 PATH，或用 `LOOPCAST_EASYTIER_CLI` 指定绝对路径。查不到时显示「P2P」，不推测实际线路。若无法连接，请确认 EasyTier 互通，且 Windows 防火墙允许此程序在虚拟网卡上接收 TCP 和 UDP。自 v0.3.0-rc.2 起，双方升级后，UDP 不通时还可尝试通过 TCP 传输语音和直播。语音连接就绪后才会显示新成员。

只有点击观看的成员才会接收画面和设备声音。共享者能在画面上看到观众人数，在成员列表中看到谁在观看。没人观看时暂停视频编码，保留本地预览。语音独立传输，停止观看后仍可通话。

每位观众会占用一份上行带宽。P2P 默认按 12 Mbps 总上行预算为语音、设备声音和网络开销预留带宽，再按观众人数分配视频码率。可在「设置 → 直播 → 高级编码设置」调整预算（2–200 Mbps），下次共享生效。实际流量会随网络和编码器变化，可能短时超出预算。多人观看时若通话卡顿，可调低预算或画质。

### 通话与共享

1. 点击麦克风图标选择入房时是否静音，按回车使用当前选择。
2. 麦克风控制发言。耳机静音同时暂停收听和发言，恢复收听时保留原来的麦克风静音状态。两个操作都可以在「设置 → 快捷键」中绑定。
3. 点「共享屏幕」，选来源、画质和声音。下次共享会记住画质，码率和编码器在「设置 → 直播 → 高级编码设置」中。
4. 点直播卡片直接观看。聚焦时成员列表自动缩为头像栏，可手动展开。双击画面或按 F11 切换全屏，Esc 逐级退出。移动鼠标可显示控件。从画面右上角或成员头像分别调整语音和直播音量（0–200%，按昵称记住）。

**2026-12-12 升级说明**　已移除按键说话。原先使用该模式的配置自动迁移到语音激活并默认静音加入，其他模式保持原值。加入页的麦克风按钮可更改入房默认值。新配置默认收起聊天。

### 多设备与回声排查（2026-12-14）

从 v0.3.0-rc.2 起，「设置 → 语音」的系统默认跟随 Windows 常规输入和输出，麦克风使用游戏聊天音频类别，减少通话时其他应用被自动降音量的情况。已手选的设备保持不变。同名设备会加编号，设备离线时显示「已选设备未连接」。离开语音设置页会停止麦克风自测。

如果共享者听到游戏声音重复，可保持共享，点耳机图标暂停收听和发言。若重复消失，逐一检查房间里的语音和正在观看的直播。若仍能听到，检查 Windows 录音设备的「侦听此设备」、声卡监听、虚拟混音器和浏览器中的其他通话。

### 共享时哪些声音会传出去

| 「设备声音」选项 | 其他人听到的共享声音 |
|---|---|
| 应用声音 | 所选窗口所属进程及其子进程。无法安全单独采集时只分享画面。 |
| 系统声音 | 排除当前 loopcast 进程树的系统声音，包括其他应用、浏览器和系统通知。 |
| 不共享声音 | 仅共享画面。 |

整屏共享可选系统声音或不共享声音。系统声音会排除此客户端播放的房间语音和正在观看的直播。若另开浏览器加入语音，浏览器声音仍可能被系统声音采集。扬声器外放经过麦克风产生的回声由「设置 → 语音 → 消除扬声器回声」处理。

命令行版 `loopcast-cli` 用于诊断和 LiveKit 无界面推流：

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
- 仅 LiveKit 模式需要一个 LiveKit 服务器和一个提供 `/api/connection-details` 的 LiveKit Meet 站点。loopcast 从那里拿令牌，本身不保存任何密钥。令牌需要带 `canUpdateOwnMetadata` 才能广播耳机静音状态（没有也能用，只是别人看不到耳机静音图标）。

## 构建

需要 Rust（MSVC 工具链）和 Visual Studio C++ 生成工具。第一次构建会下载 LiveKit 预编译的 libwebrtc，约 6 分钟。

```powershell
cargo build --release
# target\release\loopcast.exe、target\release\loopcast-cli.exe
```

LiveKit 的 libwebrtc 使用静态 CRT，仓库里的 `.cargo/config.toml` 已经为 MSVC 打开了 `+crt-static`。

### 开发检查（2026-12-13）

使用 PowerShell 7.4+，Rust 工具链需包含 rustfmt 和 Clippy。在仓库根目录执行以下命令。

```powershell
pwsh -NoProfile -File scripts/dev.ps1 verify
```

`verify` 与 Windows CI 共用入口，依次运行格式检查、Clippy（警告视作错误）、全目标构建和工作区测试。可将参数换为 `format-check`、`lint`、`build` 或 `test` 单独执行。`format` 会格式化整个工作区。`run` 启动调试版桌面客户端，默认按槽位使用独立的 `workspace-1` 至 `workspace-3` 配置，可通过 `LOOPCAST_DEV_PROFILE` 指定其他调试配置。需要音频设备、EasyTier 或可交互桌面的测试仍须单独执行。

本地可用 `git config --local core.hooksPath hooks` 启用提交检查。已有自定义钩子时请先检查现有设置。钩子检查暂存内容的空白错误和 Rust 格式，保留未暂存的编辑。协作约定见 [AGENTS.md](AGENTS.md)，本机说明可写入 Git 忽略的 `AGENTS.local.md`。

### 联网开发与防火墙（2026-12-14）

Windows 防火墙按程序路径识别应用。开发入口从 Cargo 的构建结果选择可执行文件，复制到当前用户的 `%LOCALAPPDATA%\loopcast-dev\slot-1\loopcast-dev.exe` 等固定位置再启动。三个槽位由所有工作树共享，互斥使用，程序退出后删除副本。全忙时等待一个任务结束再试。仅在信任的检出目录中使用。正式版和直接运行的 Cargo 测试不经过这些路径。

```powershell
pwsh -NoProfile -File scripts/dev.ps1 run
pwsh -NoProfile -File scripts/dev.ps1 cli --version
pwsh -NoProfile -File scripts/dev.ps1 net-test core voice_pair
```

`net-test core` 或 `net-test app` 每次执行一个指定的忽略测试。填写完整函数名，重名时加模块路径。示例程序使用 `example <示例名> [参数]`。常规 `verify` 保留原来的离线测试流程。

如需预先配置防火墙，连接 EasyTier 后在仓库根目录使用系统自带的 Windows PowerShell。先预览，再以同一用户的管理员权限单独运行安装命令。普通开发和测试使用非管理员权限。

```powershell
powershell.exe -NoProfile -File scripts/dev-firewall.ps1 Preview
powershell.exe -NoProfile -File scripts/dev-firewall.ps1 Install
```

只允许三个固定程序从当前 EasyTier 网卡、当前本机 IPv4 和该网卡子网接收入站 TCP 与 UDP，适用于网卡的任意网络类别。检测到多个 EasyTier 地址或掩码超出 /16 至 /30 时停止。网卡或地址变化后重新安装。将 `Install` 换成 `Remove` 可删除本用户的开发规则。

清理历史弹窗规则时，先运行 `Preview -Prune`，确认后再运行 `Install -Prune`。它仅清理本仓库中未运行的 Cargo 哈希测试程序和已删除工作树程序的自动允许规则。保留拒绝规则、自定义规则与正式版规则。清理不会删除任何构建产物，之后直接运行旧测试程序仍可能弹窗。

已在本机验证三个槽位的 UDP 与 TCP 连接测试、全忙时拒绝第四次启动、退出清理和 CLI 复用，验证前后开发规则均为 6 条。连接 EasyTier 并确认没有其他测试在运行后，可用 `pwsh -NoProfile -File scripts/test-dev-slots.ps1` 复测。

### 发布流程（2026-12-14）

1. 更新工作区版本、`Cargo.lock` 和 `release-notes/v版本号.md`，提交到 `main`。
2. 可选试打包 `gh workflow run release.yml --ref main -f tag=v0.3.0`。工作流检查格式、Clippy、全目标构建和测试，并构建 Windows 发布版、解压核对文件和 CLI 版本。手动运行不会发布。
3. 推送版本标签。若 `main` 上同一提交最近一次成功试打包的对应产物仍在保留期内（14 天），发布任务复用该 ZIP。否则在标签工作流内执行全套检查和打包。核对 SHA-256 后仅发布 ZIP。
4. 正式版发布成功后，工作流用仅有 `Locietta/sniffer` 写入权限的部署密钥（Actions 机密 `SNIFFER_DEPLOY_KEY`）更新 `bucket/loopcast.json`。带预发布后缀的标签不会更新稳定版下载入口或 Scoop。

## 实现

```
直播：WGC 采集 → D3D11 视频处理器缩放并转 NV12 → Media Foundation 硬件 H.264（低延迟、CBR、无 B 帧）
      → LiveKit Rust SDK 预编码直通（NativeVideoSource::new_encoded）
      WASAPI 进程环回（包含 / 排除进程树）→ Opus
语音：WASAPI 麦克风 → WebRTC APM（AEC3 / NS / AGC2，参考信号来自自己的混音输出）→ 语音门限 → Opus
      远端 NativeAudioStream → 抖动缓冲 + 重采样 + 每人增益 + 限幅 → WASAPI 输出
观看：libwebrtc 软件解码 → I420 转 BGRA（只转最新一帧）→ GPUI RenderImage
```

界面约定见 [DESIGN.md](DESIGN.md)，技术设计和 SDK 细节见 [docs/DESIGN.md](docs/DESIGN.md)。

| crate | 内容 |
|---|---|
| `crates/core` | 采集、编码、语音引擎、远端解码、房间客户端（`RoomClient`）、设置 |
| `crates/cli` | `loopcast-cli` |
| `crates/app` | `loopcast`，[GPUI](https://www.gpui.rs) + [GPUI Kit](https://github.com/longbridge/gpui-kit) 界面 |

## P2P 验证（2026-12-14）

在本机 EasyTier 网卡上分别验证了 UDP 和仅 TCP 的语音连接。模拟访客连续两次完成信令握手后断开，房主均未收到成员入房通知。另在 Windows 原生独立窗口中连续刷新测试画面，检查画面中央可拖动、工具栏按钮可点击、顶部边缘可缩放。

已在一台 Windows 电脑的 EasyTier 网卡上运行多个独立客户端实例。四方建立语音连接，三名观众分别解码同一份合成 H.264 画面、麦克风音频和设备音频。创建者离开后画面和文字聊天继续，剩余成员邀请新成员成功。另测了画面协商失败时语音和聊天继续、断线重试、静音入房、耳机静音同步、退房清理、错误邀请和进程间链接转发。桌面测试只采集测试程序自身窗口，另一客户端成功解码画面，停止观看后编码暂停，再次观看时恢复。停止共享后可用对方的邀请重新入房。另用模拟画面验证网格、聚焦和全屏。未验证跨机器 NAT、中继性能及真实多人听感。

以下测试需要 EasyTier 虚拟网卡。`four_peers` 另需带 libx264 的 FFmpeg，测试信号在内存中生成。`mesh_client_lifecycle` 使用本机音频设备并静音加入。`native_mesh` 还需要 Windows 桌面和硬件 H.264 编码器，使用独立测试配置。

```powershell
pwsh -NoProfile -File scripts/dev.ps1 net-test core voice_pair
pwsh -NoProfile -File scripts/dev.ps1 net-test core voice_pair_tcp_only
pwsh -NoProfile -File scripts/dev.ps1 net-test core signaling_alone_never_announces_a_peer
pwsh -NoProfile -File scripts/dev.ps1 net-test core screen_failure_and_reconnect
pwsh -NoProfile -File scripts/dev.ps1 net-test core four_peers
pwsh -NoProfile -File scripts/dev.ps1 net-test core mesh_client_lifecycle
pwsh -NoProfile -File scripts/dev.ps1 net-test app native_mesh
pwsh -NoProfile -File scripts/dev.ps1 net-test app native_window_follows_mailbox_resolution
```

## 音频验证

### 设备与发送端（2026-12-14）

- 本机可使用系统默认设备和按 ID 指定的输入、输出设备。麦克风驱动不支持游戏聊天时会使用默认音频类别。另一个进程的测试音在开启语音前后测得的幅度均为 31.5。此项测量不包含声卡最终输出、耳机软件和真实听感。
- `livekit_sender_stays_silent` 需要设置 `LOOPCAST_MEET_URL`。测试使用临时房间，发送合成的设备声音，观众使用静音的模拟麦克风。检查观众解码、发送端混音和进程环回，并在末尾播放一次提示音验证测量通路。不会发送真实的桌面或麦克风内容。本机观众解码了 236 个信号块，发送端混音和进程环回的峰值均为零，随后成功检测到提示音。

```powershell
cargo test --locked -p loopcast-core opens_audio_on_default_and_pinned_devices -- --ignored
cargo test --locked -p loopcast-core voice_preserves_other_app_volume -- --ignored --nocapture
pwsh -NoProfile -File scripts/dev.ps1 net-test core livekit_sender_stays_silent
```

`simultaneous_loopback` 用系统声音判断哪些频率被排除。请暂停其他应用的音频后运行。2026-12-14 首次复测受同频背景声音干扰，暂停其他音频后五个频率的背景幅度均为零。两个测试客户端的系统声音隔离分别为 43.8 和 61.3 dB，应用声音隔离均为 54.7 dB，均通过 30 dB 的检查。

### 合成信号与声学回声（2026-12-12）

- 本机 Windows 进程环回测试中，两个进程同时播放代表语音和观看直播的不同测试音，并同时采集系统与第三个应用的声音。按 10 毫秒分块计算各频率的中位幅度，用最弱目标音与最强排除音的幅度比评估隔离。两路系统声音分别为 53.8 和 75.2 dB，应用声音均为 72.6 dB。该测试只分析指定频率，不保存音频。
- 回声测试向实际 WebRTC 音频处理模块注入延迟 40 / 110 毫秒的模拟回声，单独开启回声消除。回声分别降低 38.3 / 38.0 dB。叠加近端合成信号后，输出总电平相对近端信号分别为 −0.2 / −0.4 dB。未覆盖真实房间声学、跨机通话和网络传输。
- 常规测试包含合成回声。另行运行下面的设备测试时，默认输出设备会播放约 4 秒的轻声测试音。

```powershell
cargo test --locked --workspace echo_suppression -- --nocapture
cargo test --locked --workspace simultaneous_loopback -- --ignored --nocapture
```

## 已知限制

- P2P 只编码一路画质。网络较差的观众可能降低所有人的画质，停止观看后会重新计算码率。
- Windows 版 libwebrtc 只有软件 H.264 解码，同时看多路 1080p60 会比较吃 CPU。
- 只支持 Windows；没有摄像头。
- 不同电脑与外放环境的通话听感、物理拔插设备、弹出窗口的拖动和缩放手感仍需实测。

## 许可证

MIT 或 Apache-2.0，任选其一。
