# loopcast

Windows 11 x64 客户端，为小群朋友提供语音、游戏画面与设备声音共享。所有房间通过 EasyTier 内网的 QUIC 中继连接，默认服务器为 `relay.wg.locietta.xyz`。先看 `git status -sb`，有 `AGENTS.local.md` 时也读它。

- **定位代码**　`crates/proto` 定义协议 v4 和链路估算，`crates/relay` 管房间与媒体转发，`crates/core` 管 QUIC 客户端、采集、编解码和混音，`crates/app` 管 GPUI 界面、窗口与托盘，`crates/cli` 管诊断工具。交互见 [DESIGN.md](DESIGN.md)，传输与媒体见 [docs/DESIGN.md](docs/DESIGN.md)。界面和用户文档用简体中文，代码标识符与注释用英文。
- **构建与检查**　构建统一使用 [Forge](https://github.com/0xtlt/forge)（`FORGE_EXPERIMENTAL_WINDOWS=1` + `FORGE_NO_LLVM_FALLBACK=1`，脚本自动配置），不要回退到 `cargo`/LLVM。在仓库根目录执行 `pwsh -NoProfile -File scripts/dev.ps1 verify`，与 Windows CI 一致。按需单跑 `format-check`、`lint`、`build`、`test`，`format` 会改文件。保留 MSVC 的静态 CRT 配置和 `Cargo.lock`。新增行为补回归测试。
- **联网开发**　所有工作树统一用 `pwsh -NoProfile -File scripts/dev.ps1 cli relay-check` 检查中继。其他入口为 `run`、`cli …`、`example …` 或 `net-test <core|app> <完整测试名>`。每次只选一个忽略测试，勿直接运行带哈希的测试程序或各工作树中的联网二进制。三个固定槽位全忙时等待重试。防火墙配置是独立的本机操作，见 [README.md](README.md)，日常测试不提权。
- **桌面验证**　`pwsh -NoProfile -File scripts/dev.ps1 run` 使用独立调试配置。按 [README.md](README.md) 选择需要设备的测试，说明实测范围。只采集专用测试窗口，避免操作用户的键鼠、录制桌面或加入真实房间。不要记录邀请密钥、房间密码、令牌或私人配置。用户要求启动已发布的便携版长期使用时，通过 Windows 资源管理器启动，避免随临时命令会话结束而退出。
- **媒体约束**　麦克风与设备声音独立，系统声音排除本进程树。应用声音采集失败时保持无声。只向主动观看的成员发画面和设备声音。检查 `share_id`，验证停止观看、重新共享、断线和退房后的清理。
- **协作**　保留其他人的改动。临时工作树放在 `.worktrees/`，日志放在 `notes/runs/` 或 `target/`。提交前检查暂存差异。发布按 README 的发布流程（试打包可选），只有用户要求时才推送、打标签或发布。
