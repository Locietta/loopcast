# loopcast

Windows 11 x64 语音和屏幕共享客户端。朋友们接入同一个 [EasyTier](https://www.easytier.cn/) 内网后，通过 QUIC 中继通话、聊天和观看游戏直播。每位共享者只上传一路画面，中继只向主动观看的人转发画面和设备声音。

## 安装与更新

- **便携版**　从 [GitHub Releases](https://github.com/Locietta/loopcast/releases/latest) 下载 Windows x64 `.7z` 压缩包，解压到单独、可写的文件夹（Windows 11 资源管理器可直接解压，也可用 7-Zip），双击 `loopcast.exe`。程序未签名，可用 `Get-FileHash 文件名.7z -Algorithm SHA256` 核对发布页上的 SHA-256。
- **自动更新**　便携版启动时及之后每六小时检查稳定版，优先从 EasyTier 内网镜像（`https://relay.wg.locietta.xyz/releases/latest.json`）直连下载，失败时自动回退到 GitHub Releases；下载后核对 SHA-256，完全退出时安装。停留在托盘时不会安装。离开房间后也可点标题栏的「重启更新」。在「设置 → 常规」可关闭自动更新或手动检查。上一个程序保留为 `.loopcast-previous.exe`。
- **Scoop**　首次使用执行 `scoop bucket add sniffer https://github.com/Locietta/sniffer`，再执行 `scoop install sniffer/loopcast`。此版本由 Scoop 管理，退出后用 `scoop update loopcast` 更新。
- **迁移**　设置在程序目录的 `config/config.toml`，最近五次运行日志在 `logs/`。首次启动时，若本地没有配置，会从 `%APPDATA%\loopcast\config.toml` 复制有效的旧配置，保留原件。换目录时可一起复制 `config/`。Scoop 升级保留这两个目录。分享给朋友时请直接发发布页链接，避免带上个人配置和日志。

## 加入房间

1. 连接 EasyTier，确认能解析默认服务器 `relay.wg.locietta.xyz` 并访问 UDP 7885。使用其他中继时，在「服务器」旁点「更改」，填写主机名或 `主机名:端口`。
2. 填写昵称和房间名，按需设置密码，确认麦克风状态后加入。点击居中的头像或昵称即可编辑个人资料。编辑昵称或服务器时，按 Enter 确认，按 Esc 撤销。标题栏显示房间是否有密码，旧版中继显示状态未知。新版中继会拒绝带密码加入无密码房间。第一位成员创建房间，其他人使用同一台服务器、相同房间名和密码加入。最后一人离开后房间结束。网络故障导致入房失败时可直接重试，修改服务器或房间名会清空密码。
3. 用「复制邀请链接」分享 `loopcast://服务器/房间名`。链接不含密码，请另行告知朋友。粘贴邀请后核对服务器和房间，再加入。
4. 入房后断线，桌面端会自动重连。恢复后需重新发起共享或点击观看。遇到连接问题，先检查内网 DNS、UDP 连通性、服务器证书和双方协议版本。

客户端与中继使用协议 v4（QUIC 数据报 + 自适应 RS FEC + 选择性 NACK）、BBR 和 TLS 1.3，默认按 Windows 系统根证书验证服务器。中继负责转发房间消息和媒体，请使用可信服务器。

### 通话、聊天与共享

1. 点击麦克风图标切换「开麦进入」和「静音进入」。单击最近的房间或用 Tab 聚焦后按 Enter 可填入房间名和服务器，双击会按当前麦克风状态直接加入。切换房间或服务器会清空原密码。移除后可点击提示撤销。其他服务器的房间旁会显示地址，悬停可查看完整信息。旧版历史只记录了房间名，升级时会按已保存的服务器补全，请在加入前核对。
2. 麦克风控制发言。耳机静音同时暂停收听和发言，恢复收听时保留原来的麦克风静音状态。两个操作都可以在「设置 → 快捷键」中绑定。
3. 点「共享屏幕」，默认打开「窗口」页。当前页的缩略图会自动更新，点刷新可重新列出来源。用鼠标或方向键选中来源，核对画质和声音，再点「共享此窗口」或「共享整个屏幕」。直播时，标题栏显示所选来源、观看人数和设备声音范围。点击可查看直播详情和观众名单（旧版中继仅显示人数）。选择「切换共享内容」后，整屏共享会暂时停止发送画面和设备声音，语音不受影响。取消会继续原直播，确认会结束原直播并启动新共享，观众需重新点击观看。下次共享会记住画质，手动码率上限在「设置 → 直播 → 高级编码设置」中。
4. 点直播卡片直接观看。多人直播时点标题栏「直播」切换画面，已观看的直播会继续播放。默认同时收听，可开启「只听当前直播」，回到网格后恢复混音。画面上的扬声器只控制该路直播，不影响语音。聚焦时成员列表自动缩为头像栏，可手动展开。双击画面或按 F11 切换全屏，Esc 逐级退出。移动鼠标可显示控件。独立窗口右上角的返回箭头可将画面移回主窗口，继续观看。主窗口画面上的 × 可停止观看。
5. 直播时可右键点击托盘图标，选择「停止共享」继续语音通话。从托盘离开房间或退出 loopcast 前会提示确认结束直播。关闭窗口设为「直接退出」时，直播中默认仍会确认，可在「设置 → 常规」关闭此保护。
6. 翻阅聊天记录时，新消息不会打断阅读。向上滚动后可点「回到底部」。隐藏聊天时，聊天按钮上的感叹号表示有消息发送失败，点击可跳到聊天底部重试。点「↓ N 条新消息」跳到最新消息，也可以自行滚动到底部。
7. 点成员头像或画面右上角的调节图标，可分别调整语音和直播音量（0–200%，按昵称记住，同名成员用编号区分，同名时的调整只在本次连接生效）。点扬声器图标静音，再点恢复上次音量。「恢复默认音量」将面板中显示的音量调回 100%。
8. 点击房间左下角的头像或昵称，也可点击成员列表中的自己，修改头像和昵称。头像默认显示昵称首字，也可选择 10 MB 以内的 PNG、JPEG、WebP 图片。图片在本机居中裁剪为 80×80 缩略图。点「移除图片」恢复昵称首字。点「保存」后才同步昵称和缩略图，取消或关闭会放弃修改。旧中继不支持实时同步，昵称下次入房生效，头像仅自己可见。

### 画质与硬件

画质可选 720p、1080p、1440p 或原始分辨率，支持 30 / 60 fps。直播中点击标题栏的直播状态即可调整画质上限，观众无需重新观看。设置会保留到下次直播。共享和观看需要兼容的硬件编解码器。客户端按 AV1、HEVC、H.264 的优先顺序选择所有参与观看的设备都支持的格式。带宽不足时自动调整码率、分辨率和帧率。无人观看时暂停编码并保留本地预览。

### 共享时哪些声音会传出去

| 「设备声音」选项 | 其他人听到的共享声音 |
|---|---|
| 应用声音 | 所选窗口所属进程及其子进程。无法安全单独采集时只分享画面。 |
| 系统声音 | 排除当前 loopcast 进程树的系统声音，包括其他应用、浏览器和系统通知。 |
| 不共享声音 | 仅共享画面。 |

共享整个屏幕时，loopcast 会暂停发送 Windows 聊天通知，未读消息仍会计数。停止共享后按原设置恢复通知。其他应用的弹窗仍可能出现在画面中。

窗口和整屏共享分别记住上次使用的声音选项，也可以在「设置 → 直播」中更改。整屏共享默认不共享声音，开启系统声音后，音乐和通知音也会传给观众。系统声音会排除此客户端播放的房间语音和正在观看的直播。若另开浏览器加入语音，浏览器声音仍可能被系统声音采集。扬声器外放经过麦克风产生的回声由「设置 → 语音 → 消除扬声器回声」处理。

设置中的服务器和码率上限在按 Enter、移开焦点或关闭设置时保存。输入有误时，按 Enter 可继续修改，离开输入框会恢复原值。

加入页的设置默认打开「常规」，房间内默认打开「语音」。在「设置 → 语音」可播放扬声器测试音、恢复推荐设置（保留已选设备）、切换设备，测试麦克风，调整语音激活门限、增益、回声消除和降噪。若听到重复的游戏声音，可先暂停收听排查其他成员的语音和直播，再检查 Windows 的「侦听此设备」、声卡监听和虚拟混音器。

## 命令行诊断

便携包内的 `loopcast-cli.exe` 可单独使用。开发工作树请用下节的脚本入口。以下示例只用于独立测试房间和专用测试窗口，先用 `list` 确认来源。省略窗口或显示器参数时，录制和共享默认使用主屏幕。

```powershell
.\loopcast-cli.exe codecs
.\loopcast-cli.exe relay-check
.\loopcast-cli.exe list
.\loopcast-cli.exe record --window 测试窗口 --seconds 5 --out test.h264
.\loopcast-cli.exe publish --room loopcast-dev-video-01 --name 共享端 --window 测试窗口 --profile 720p60 --bitrate 6 --audio app --seconds 60
.\loopcast-cli.exe watch --room loopcast-dev-video-01 --seconds 20
.\loopcast-cli.exe voice-test --local
.\loopcast-cli.exe voice-test --room loopcast-dev-voice-01 --seconds 10
```

- `codecs` 探测原生 NVENC 和 Media Foundation 编解码器。`record` 只写本地 H.264 裸码流。
- `relay-check` 默认使用独立临时房间，验证聊天确认、订阅协商、10 ms Opus 测试音、合成视频数据报与逐跳 RS 丢包恢复转发和取消订阅。它不会采集麦克风或桌面，也不测试显卡解码。自签名测试中继可通过 `--cert-sha256` 指定已核实的证书指纹。
- `publish` 的 `--audio auto` 对窗口使用应用声音，对屏幕使用系统声音，也可指定 `app`、`system` 或 `none`。`watch` 自动订阅房间里的共享并报告编码、分辨率、解码帧率和收到的音频包数，不打开麦克风或播放声音。
- `voice-test --local` 只在本机回听。联网语音测试会开启麦克风并发送声音，房间名必须以 `loopcast-dev-voice-` 开头。
- 联网命令可用 `--server` 指定中继。`publish`、`watch` 和联网语音测试可用 `--secret` 指定房间密码。命令行参数可能出现在终端历史中，请使用测试密码。

## 开发与验证

使用 PowerShell 7.4+、[Forge](https://github.com/0xtlt/forge)（零 LLVM 的 Rust 代码生成后端与共享构建缓存；`install.ps1` 会自动安装配套的稳定版 Rust 工具链、rustfmt 和 Clippy）和 Visual Studio C++ 生成工具。保留仓库的静态 CRT 配置和 `Cargo.lock`。在仓库根目录执行以下命令。

```powershell
$env:FORGE_HOME = "$(Split-Path -Qualifier $PWD)\.forge" # 放到开发盘根目录，跨项目共享且不占 C 盘
irm https://raw.githubusercontent.com/0xtlt/forge/main/install.ps1 | iex
pwsh -NoProfile -File scripts/dev.ps1 verify
forge build --locked --release -p loopcast -p loopcast-cli
```

`verify` 与 Windows CI 共用入口，依次执行 `format-check`、`lint`、`build`、`test`。各步骤可单独运行，`format` 会修改文件。常规测试包含本机回环中继，不依赖内网服务器。可用 `git config --local core.hooksPath hooks` 启用暂存区检查。协作约定见 [AGENTS.md](AGENTS.md)。

### 联网开发与防火墙

```powershell
pwsh -NoProfile -File scripts/dev.ps1 run
pwsh -NoProfile -File scripts/dev.ps1 cli relay-check
pwsh -NoProfile -File scripts/dev.ps1 cli codecs
pwsh -NoProfile -File scripts/dev.ps1 example dialogs
```

双客户端实测可先运行 `pwsh -NoProfile -File scripts/dev.ps1 example local_relay`。它只监听本机回环地址，输出地址和证书指纹，供两个独立调试配置使用。按 Ctrl+C 停止，也可在命令末尾传入已有标记文件路径，删除标记文件即停止。

脚本将目标复制到当前用户的 `%LOCALAPPDATA%\loopcast-dev\slot-1\loopcast-dev.exe` 等固定路径，退出时删除副本。所有工作树共用三个槽位，全忙时等待后重试。调试配置默认按槽位隔离，可用 `LOOPCAST_DEV_PROFILE` 指定。仅在信任的检出目录中使用。

日常开发无需提权。若本机确需配置入站防火墙规则，连接 EasyTier 后先用 `powershell.exe -NoProfile -File scripts/dev-firewall.ps1 Preview` 预览。该脚本针对三个开发槽位，限定当前 EasyTier 网卡、本机 IPv4 和同子网的入站 TCP、UDP。确认后由同一用户单独以管理员权限执行 `Install`，用 `Remove` 清除规则。网卡或地址变化后需重新检查。空闲时可用 `pwsh -NoProfile -File scripts/test-dev-slots.ps1` 检查槽位互斥及清理。

### 设备与桌面测试

每次只运行一项。硬件回环需显卡支持，语音设备测试会打开麦克风和扬声器，隔离测试会播放轻声测试音，窗口测试需交互式桌面。只采集专用测试窗口。跨机延迟、真实听感和不同显示缩放比例需另行实测。

```powershell
pwsh -NoProfile -File scripts/dev.ps1 net-test core hardware_codec_roundtrip
pwsh -NoProfile -File scripts/dev.ps1 net-test core opens_audio_on_default_and_pinned_devices
pwsh -NoProfile -File scripts/dev.ps1 net-test core simultaneous_loopback
pwsh -NoProfile -File scripts/dev.ps1 net-test app native_window_follows_mailbox_resolution
```

### 发布流程

1. 更新工作区版本、`Cargo.lock` 和 `release-notes/v版本号.md`，提交到 `main`。
   便携包为平铺 `.7z` 压缩包（LZMA2 + BCJ2），必须含 `loopcast.exe`，不能含子目录、`config`、`logs`、`profiles`、Scoop 清单或以 `.loopcast` 开头的文件。
2. 可选试打包 `gh workflow run release.yml --ref main -f tag=v0.5.0`。工作流检查格式、Clippy、全目标构建和测试，并构建 Windows 发布版、解压核对文件和 CLI 版本。手动运行不会发布。
3. 推送版本标签。若 `main` 上同一提交最近一次成功试打包的对应产物仍在保留期内（14 天），发布任务复用该 `.7z` 压缩包。否则在标签工作流内执行全套检查和打包。核对 SHA-256 后仅发布 `.7z` 压缩包。
4. 正式版发布成功后，工作流用仅有 `Locietta/sniffer` 写入权限的部署密钥（Actions 机密 `SNIFFER_DEPLOY_KEY`）更新 `bucket/loopcast.json`；EasyTier 内网镜像会定时从 GitHub Releases 自动拉取并校验 SHA-256。带预发布后缀的标签不会更新稳定版下载入口、内网镜像或 Scoop。

## 实现

- 视频由 WGC 采集，支持 HDR FP16 的 GPU 色调映射和 Windows 11 24H2 脏区域检测。画面按 BT.709 有限范围转换，优先使用原生 NVENC，回退到 Media Foundation MFT，多卡设备可在设置中显式选择 GPU。峰值受限 VBR 和自适应画质阶梯控制带宽。视频通过无序 QUIC 数据报传输，配合逐跳自适应 Cauchy RS FEC（支持 AVX2/SSSE3 加速）与选择性 NACK 降低丢包尾延迟；接收端通过 Media Foundation 硬件解码及 DirectComposition 零拷贝显示。
- 音频使用 WASAPI 和纯 Rust 的 `sonora`、`rusty-opus`。语音为 32 kbps 单声道并启用 DTX，设备声音为 96 kbps 立体声。接收端重排乱序数据报，按播放时钟对齐画面和设备声音。

界面约定见 [DESIGN.md](DESIGN.md)，传输与媒体设计见 [docs/DESIGN.md](docs/DESIGN.md)。

## 许可证

MIT 或 Apache-2.0，任选其一。
