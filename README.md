<p align="center">
  <img src="assets/icon.svg" width="108" height="108" alt="RustFlows Logo">
</p>

# RustFlows

RustFlows 是一个使用 Rust（edition 2024 / Rust 1.96+）编写的跨平台远程桌面、软件 KVM、远程终端与受控 CLI 系统。macOS、Windows、Linux（含无图形服务器）、Android、iOS 以及 Meta Quest（Horizon OS）共用同一个程序（[apps/rustflows](apps/rustflows)），仅通过目标三元组与 Cargo feature 组合产出各平台二进制或库。

## 直接下载安装（GitHub Releases）

前往 [Releases 页面](https://github.com/732857315/rustflows/releases/latest) 直接下载对应平台安装包（随附 `SHA256SUMS`）：

| 平台 | 推荐安装包 | 说明 |
|---|---|---|
| **Windows (64位)** | `rustflows-v*-windows-x86_64-setup.exe` | 双击向导安装，默认免 UAC 安装到用户目录，支持可选管理员 `SYSTEM` 系统服务（锁屏/UAC 交互）、快捷方式与卸载清理、应用内自动更新；另有免安装 `.zip` |
| **macOS 通用版（M1–M4 + Intel）** | `rustflows-v*-macos.dmg` | 通用二进制（Universal `arm64 + x86_64`），拖入「应用程序」即用；采用固定 `dev.rustflows.app` 标识的 ad-hoc 签名，首次若提示“无法验证开发者”，前往「系统设置 → 隐私与安全性」点「仍要打开」或执行 `xattr -cr /Applications/RustFlows.app` |
| **Linux 桌面 (Ubuntu / Debian)** | `rustflows-v*-linux-x86_64.deb` | 双击安装或 `sudo apt install ./rustflows-v*-linux-x86_64.deb`；另有 `.tar.gz` |
| **Linux 无图形服务端** | `rustflows-v*-linux-headless-x86_64.tar.gz` | musl 静态链接独立 `agent` / `server` / `ctl`，**零 UI 依赖** |
| **Android 手机 / 平板** | `rustflows-v*-android.apk` | 已签名 APK（含纯 SDK Java/JNI `MediaProjection` + `AccessibilityService` 宿主胶水与 `classes.dex`） |
| **Meta Quest 3 / VR 头显** | `rustflows-v*-quest.apk` | Horizon OS 空间大屏、1.25× 缩放与手柄激光指针适配 |
| **iOS / iPadOS** | `rustflows-v*-ios-unsigned.ipa` | AltStore / SideStore / Sideloadly / TrollStore 侧载；另有 `ios-xcframework.tar.gz` |

## 核心能力

- **统一工作台与三态主题 GPU UI**：原生 `winit + wgpu + glyphon`，默认跟随系统主题（支持一键切换深色/浅色）、底部 Toast 通知、全局 `⌘1..5`（`Ctrl+1..5`）切页与 `⌘V/⌘C` 快捷键；首页**设备**工作台聚合本机 IP/指纹/短码一键复制、统一快速直连、设备筛选/搜索卡片，以及分类**设置**页（常规 / 键位 / 协同 / 账号 / 网络 / 剪贴板与文件 / 诊断 / 关于）。
- **远程桌面（RFT2 混合编码 + 硬件 H.264 + 实时音频 + 远程文件管理）**：多会话顶部标签与最多 **4 路并发 2×2 宫格**、实时路径/编码/分辨率/FPS 状态栏、多显示器切换、自适应/1:1 缩放、本地只读锁、工具栏**声音**开关（4:1 IMA-ADPCM + 静音门限）、PNG 截图、完整内联**远程文件管理器**（浏览、上传、下载 SHA-256 校验、新建目录、重命名、删除并拦截根目录/盘符）、`Ctrl+Alt+F` / `F11` 全屏、交互态隐藏本机光标消除双鼠标；默认支持 2K（2560px）`RFT2` 4:4:4 混合编码（动态 JPEG + 静止无损 LZ4 精修），支持 macOS/iOS VideoToolbox 与 Windows Media Foundation H.264 编解码及动态码率估计（`BitrateEstimator`）。
- **软件 KVM、无缝切屏与统一键位**：支持**本地直控**（越边切键鼠）与**无缝切屏**（鼠标越边直接全屏接管远端画面并自动隐藏顶栏/消除双鼠标）；多显示器拖拽吸附排列、按键账本与看门狗、跨设备键位方案（智能适配 / 统一 Mac / 统一 Win / 原生）及本机键位映射。
- **隐私黑屏防窥与系统操作**：支持被控时自动黑屏隐藏物理屏、解除控制后自动熄屏、远程音量读取/调节/静音，以及锁屏/睡眠/重启/关机/`Ctrl+Alt+Del`（`RFSY`，重启/关机仅限同账号，`CAD` 在 Windows 需已安装 `SYSTEM` 服务）；本机随时可按 `Ctrl+Alt+Esc`（Windows）或 `Control+Option+Esc`（macOS）紧急解除黑屏。
- **跨平台多标签终端（内置 `pty://` + SSH）**：桌面端支持内置受控远程 PTY（`RFSH`，Windows ConPTY / Unix PTY，自动响应 `ESC[6n]` DSR 查询并支持在未开启时一键「远程开启并重连」）、系统 OpenSSH 直连、`user@rf://` 加密隧道与 `~/.ssh/config` 扫描；**Android / Meta Quest / iOS** 同步支持 `pty://` 与内置纯 Rust `russh` `0.54`（`ring` 后端、交互密码认证与严格 SHA-256 TOFU `known_hosts`）。
- **远程控制命令行、常驻守护与多设备编排（`ctl` / `daemon` / `fabric`）**：支持全局 `--profile <名称>` / `--data-dir <目录>` 同机多实例完全隔离与 `agent --listen` / `--listen-range` 多端口多会话并发（共享单一输入租约）；`rustflows daemon` 维护常驻加密连接池与带 Bearer 令牌的本地 JSON-RPC 2.0 控制总线（毫秒级复用）；内置端到端加密多路复用正向/反向端口转发（`RFTN` `-L/-R`）与远端 Chrome/Edge/WebView `browser cdp` 调试探测；支持 `fabric.toml` / JSON 声明式组合多台电脑、手机、Quest 3 与裸机板卡。
- **内置 MCP Server 与 AI / SI / 人类三方协同（`rustflows mcp`）**：原生提供 stdio 与 Streamable HTTP MCP 服务端（24 个调试、测试、编程、浏览、裸机、Rattle 强兼容与编排 Tool），支持最小权限设备/能力范围与 TTL 租约、操作审计环形日志，以及人类随时一键全局或单设备接管暂停。
- **Rattle 语言跨后端强兼容插件（`rf-rattle` + `rf-plugin-rattle`）**：在不修改 Anthropic Rattle（`.rt` / `.rs` Rust 方言）源码的前提下，将 `#![dialect(Rust)]`、`#[total]`、`#[never_panics]`、`#[derive(Drop)]`、`ghost`/`proof`/`impl Model`、`requires`/`ensures`/`always` 契约、`std::io::{Errno, read, write}` 与 `fn main() -> u8` 强兼容转译并通过 LLVM 编译运行到 macOS / Windows / Linux / ARM64 / RISC-V / ARM Cortex-M / WASM；自动将可判定 AnTT 契约降级为运行期断言或 `#[cfg(kani)]` 证明义务，并支持反向导出官方 `MODULE.bazel` + `BUILD.bazel` + `specs/Lib.antt`、经 `--remote <Linux设备>` 借用 RustFlows 送往远端 x86-64 Linux 节点做真实形式化证明，以及超时保护的沙盒协处理器调用。
- **无操作系统裸机与纯硬件支持（`rf-bare` + `rustflows bridge`）**：新增 `#![no_std]` 零堆分配、零 `unsafe`、零系统时钟依赖的 `rf-bare` 协议核心（COBS + CRC32C 成帧 + X25519 1-RTT 双向认证 + ChaCha20-Poly1305 AEAD），支持 ARM Cortex-M（`thumbv7em-none-eabihf`）、RISC-V（`riscv32imc-unknown-none-elf`）与 WebAssembly（`wasm32-unknown-unknown`），提供串口/控制台、GPIO、原始 USB-HID、MMIO 读写、单色 OLED 帧缓冲与无 POSIX 固件监视器；内置 CH9329 纯硬件 USB-HID 编码器，可零软件控制 BIOS / UEFI / 无操作系统主机。
- **16 MiB 剪贴板同步与文件传输**：双向同步纯文本与最大 16 MiB PNG 图片（自动 768 KiB 分片、单次分片上限 256 片防放大分配、严格校验 8 字节 PNG 魔数、双向防回声）；文件拖入分块传输并逐块 + 整文件 SHA-256 校验。
- **智能路由与零服务器跨公网互联**：默认传输为 **TLS 1.3 + 公钥指纹（SPKI SHA-256）固定**（禁用 0-RTT 与会话恢复，兼容 `v0.4–v1.0`），由 `rf-route`（`PathRouter`、`SessionRouter`、迟滞/冷却与 `MigrationGuard`）按优先级与策略排序：
  1. **局域网 / VPN / 公网 IPv6 双栈直连**（`直连`）；
  2. **STUN + Git Issue 临时信令 + UDP 双向打洞**（`P2P 打洞`）；
  3. **可选零信任密文中继**（`rustflows server`，`中继`）；
  4. **Git Issue 评论端到端密文通道**（`Git 通道`）。
- **多平台多账号冗余目录与签名策略**：支持 GitHub / Gitee / GitLab / Codeberg 及自建 Gitea / Forgejo / GitLab 并行热备与跨账号共享仓库（经 `rf-git-control::SafeRemoteUrl` / `RepositoryName` 校验）；支持在账号私有仓库放置可选 `policy.json`，通过 `rf-account` + `Ed25519AdminVerifier` 校验管理员签名、绑定撤销列表/分组扩展签名，并在本地 `policy-state.txt` 持久化版本、签发时间与管理员公钥固定以防回滚（撤销设备自动失去同账号免确认权限；未配置 `policy.json` 时保持静默兼容）。
- **密码策略、国密原语、密钥库与 QUIC**：
  - `rf-crypto-policy` + `rf-link::crypto` / `rf-link::sm` 提供 INTL（默认 `intl-tls13-v1`）、CN（`cn-sm2-sm3-sm4-v1`，纯 Rust SM2/SM3/SM4-CTR + HMAC-SM3 Encrypt-then-MAC）与 Hybrid 策略协商及抗降级抄本认证（Ed25519 / SM2）。
  - `rf-link::keychain` + `Identity` 提供 macOS `security` CLI、Linux `secret-tool`、Windows DPAPI 密封（`device.key.sealed`）、密钥轮换（`Identity::rotate`）、对称 6 位数字 + 4 词 SAS 短认证码及配对二维码（CLI 终端字符码 + GUI 像素级渲染）。
  - `rf-link::quic` 基于无 Tokio 的 `quinn-proto`（`ring` + `rustls-ring`）与同步 `UdpSocket` 驱动线程，复用 SPKI 指纹固定并支持客户端 UDP 路径迁移（`QuicConnection::migrate`）。
  - **说明**：为保持与 `v0.4–v1.0` 全版本互通，设备间默认控制/数据通道仍为 `INTL TLS 1.3` over TCP/UDP/Relay/Git；SM2/SM3/SM4 与 QUIC 目前作为已实现并通过单测/回环/迁移测试的 `rf-link` 原语与可选能力提供，尚未替换默认 TCP TLS 1.3 控制面。
- **自动更新与开机自启**：桌面端支持用户级开机自启（Windows 无黑窗 GUI 子系统）；内置 GitHub Releases 自动更新（支持系统代理自动探测、15s 建连 / 20s 首包超时、GitHub 代理优先与加速镜像直连优先双路并发竞速、`SHA256SUMS` 强制校验、原子替换并在 macOS 刷新 `Info.plist` 与固定标识 ad-hoc 签名、`~/Downloads` 无 TCC 权限时自动回退至应用数据目录、重启后恢复页面与会话）。
- **防界面冻结机制**：被控端断开、重连抢占或开关音频时，仅同步释放输入注入器以防卡键，视频/音频/ConPTY/SSH 句柄统一移交后台线程异步回收；Windows DXGI/MF/WASAPI 线程初始化与调用均设 3 秒超时与有限时间 `join`，避免底层驱动卡顿锁死主窗口。

## 快速上手

需要 Rust 1.96+（参见 [rust-toolchain.toml](rust-toolchain.toml)）。

### 1. 启动统一界面或命令行自检

```bash
cargo run -p rustflows
cargo run -p rustflows -- info
cargo run -p rustflows -- selftest
cargo run -p rustflows -- check-update --apply
```

### 2. 使用 `rustflows ctl` 远程控制

```bash
# 发现设备、查看信息与修改同账号远端设置
rustflows ctl devices --sync
rustflows ctl info MSI2024
rustflows ctl settings MSI2024 set allow_remote_shell=1

# 命令行（单次执行与交互式 PTY 终端）
rustflows ctl exec MSI2024 -- hostname
rustflows ctl exec --help
rustflows ctl exec MSI2024 --preset disk
rustflows ctl --json exec MSI2024 --timeout 15000 --preset system
rustflows ctl shell MSI2024 --cols 120 --rows 36

# 画面截图与键鼠
rustflows ctl screenshot MSI2024 screen.png
rustflows ctl click MSI2024 640 360
rustflows ctl key MSI2024 ctrl+c

# 文件管理与系统控制
rustflows ctl ls MSI2024
rustflows ctl put MSI2024 ./report.pdf
rustflows ctl volume MSI2024 30
rustflows ctl privacy MSI2024 on
rustflows ctl lock MSI2024

# 本机身份、配对二维码、SAS 短认证码、密钥库迁移与策略状态
rustflows ctl identity show
rustflows ctl identity qr
rustflows ctl identity sas MSI2024
rustflows ctl identity seal        # Windows 走 DPAPI；macOS/Linux 走系统钥匙串
rustflows ctl identity rotate --yes
rustflows ctl policy status
```

#### 1.3.0 跨平台终端

设备页输入 `user@host`、`user@rf://指纹` 或 `pty://设备名` 后按回车即可连接终端。会话中的「命令」菜单与 `ctl exec --preset` 共用下表。已识别的设备按目标系统选择命令。直接 SSH 连接默认使用 Unix 命令，在「命令」中可以为当前标签切换平台。点击命令会立即执行。

| 预设 | Windows PowerShell | macOS / Linux | Android / Quest |
|---|---|---|---|
| `system` | 系统版本 | 内核信息 | Android 版本 |
| `disk` | 文件系统驱动器 | 已挂载磁盘 | 数据分区 |
| `uptime`、`pwd`、`user` | 运行时间、当前目录和用户 | 同左 | 同左 |
| `git`、`docker` | 需要对应工具 | 需要对应工具 | 不提供 |

桌面和无图形客户端可运行 `ctl`。Android 与 Quest 从应用内进入终端，被控时优先用系统伪终端，系统限制下退回管道，回退时不保证全屏交互与窗口缩放。远程命令行仍需同账号授权和远端开启相应权限。

`ctl --json exec` 在命令结束后输出一个 JSON 对象。`code` 为远端退出码，`output` 合并标准输出与错误输出，按 UTF-8 保留前 4 MiB，超出时 `truncated` 为真。连接、权限或超时错误返回 `ok=false` 与 `error`。不带 `--json` 则实时输出。使用 `--` 分隔远端命令，避免将命令参数解析为本地选项。原始命令使用被控端的 Shell 语法。

### 3. Windows SYSTEM 系统服务（锁屏 / UAC / `Ctrl+Alt+Del`）

以管理员权限运行（或在 Inno Setup 安装向导中勾选对应选项）：

```powershell
rustflows.exe service status
rustflows.exe service install
rustflows.exe service uninstall
```

服务以 `LocalSystem` 运行于 Session 0，通过 `WTSGetActiveConsoleSessionId` + `CreateProcessAsUserW` 在活动控制台会话中启动 worker（**不启用 `--unattended`**，严格沿用同账号自动同意与 `allowed.txt` 白名单），并通过受 SDDL 与随机令牌保护的命名管道 `\\.\pipe\RustFlowsSasBroker` 代理 `SendSAS`。

### 4. 启动独立无界面被控端 / 零信任密文中继

```bash
# 零信任密文中继
RUSTFLOWS_RELAY_TOKEN="your-shared-secret" rustflows server --listen 0.0.0.0:47800

# 独立无界面被控端（支持多端口、端口段与多会话并发）
rustflows --profile lab-1 agent --listen 0.0.0.0:47803,127.0.0.1:47903 --max-sessions 16
rustflows --profile lab-2 agent --listen-range 47810-47899 --ssh-forward 127.0.0.1:22

# 常驻控制守护、内置 MCP Server（供 AI / SI 直接编排）与加密端口转发 / 浏览器 CDP 调试
rustflows daemon --listen 127.0.0.1:47990
rustflows mcp --actor ai:debugger --allow-devices "MSI*,esp32-*" --allow-caps read,exec,tunnel,bare --ttl 3600
rustflows ctl tunnel forward MSI2024 19222 9222
rustflows ctl tunnel reverse MSI2024 3000 3000
rustflows ctl browser cdp MSI2024 --remote-port 9222
rustflows ctl fleet-exec local,MSI2024 -- uname -a

# 无操作系统裸机桥接（#![no_std] 零堆分配 rf-bare / CH9329 BIOS 硬件键鼠）与工作台编排
rustflows bridge --virtual-board esp32-s3 --bare-listen 127.0.0.1:47910
rustflows fabric ./fabric.toml run

# Rattle 强兼容插件（跨后端编译运行 .rt/.rs、契约防线、裸机交叉编译、反向导出 Bazel 与远端证明）
rustflows rattle info
rustflows rattle selftest
rustflows rattle run ./main.rt --contracts check
rustflows rattle build ./bare_cobs.rt --no-std --target thumbv7em-none-eabihf -o cobs.rlib
rustflows rattle audit ./crates/rf-bare
rustflows rattle export-bazel ./crates/rf-bare -o ./out-bazel
rustflows rattle verify ./main.rt --remote linux-x64-box
```

## 平台支持与验证状态

| 平台 | 产物类型 | 当前已实现 | 验证状态与已知边界 |
|---|---|---|---|
| **macOS** | 通用 `.dmg`（`arm64 + x86_64`）+ `.tar.gz` | 控制端、被控端、中继、CLI、`CGDisplayStream` 采集、VideoToolbox H.264（含动态码率）、RFT2、CoreAudio `AudioQueueNewOutput` 播放、KVM/无缝切屏、零 LUT 隐私黑屏与熄屏、剪贴板（文本 + 16 MiB PNG）、PTY/OpenSSH、`security` 钥匙串 CLI | **真机与 Windows 双向实测通过**（远程桌面、KVM、ConPTY 终端、`ctl` CLI、文件管理、音量、自动更新）。`audio_capture` 尚未实现（`false`，不支持采集 macOS 系统声音发往远端）；开源发布为 ad-hoc 签名，未做 Apple Developer ID 公证 |
| **Windows** | Inno Setup `.exe` + `.zip` | 控制端、被控端、中继、CLI、DXGI 1.2 Desktop Duplication（`CreateDXGIFactory1` 多显卡枚举 + GDI 首帧预填充与黑帧 16 点交叉回退）、Media Foundation H.264 编解码、WASAPI 环回采集/播放、`IAudioEndpointVolume` 音量、SYSTEM 系统服务与 SAS 代理、KVM/无缝切屏、WDA 隐私黑屏与熄屏、ConPTY/OpenSSH、DPAPI 密钥密封 | **真机（Windows 11 2560×1440 混合显卡）与 macOS 双向实测通过**（DXGI 采集无黑帧、ConPTY 终端、`ctl exec`/文件/音量/设置、`service status`、自动更新）。SYSTEM 服务锁屏 `CAD` 与 MF H.264 硬件编码输出在不同显卡/驱动上请结合目标环境实测；DPAPI 绑定当前登录用户，与 SYSTEM 服务共享同一目录时请为服务单独指定 `--data-dir` |
| **Linux 桌面** | `.deb` + `.tar.gz` | X11（XRandR/XGetImage/XTest）、Wayland `xdg-desktop-portal`（`ScreenCast` + `RemoteDesktop`，经 `gdbus` + `gst-launch-1.0 pipewiresrc`）、VA-API H.264 挂钩（`ffmpeg h264_vaapi`）、PipeWire/PulseAudio（`parec`/`pacat`/`pw-cat`）、X11/Wayland 剪贴板、PTY/OpenSSH、`secret-tool` | **CI 构建与单元/交叉 Clippy 通过；尚未在 Linux 桌面真机运行验证**。注意：`gdbus call` 使用短生命周期 D-Bus 连接，若部分 Wayland 合成器在总线断开时立即销毁 Portal 会话，可能影响后续 `Start`/输入注入；VA-API rawvideo 管道忽略即时 `force_keyframe` |
| **Linux 无图形** | 静态 musl `.tar.gz` | 独立 `agent`、受限回环 `--ssh-forward`、`server`、`ctl`（**零 UI 依赖**） | 通过 `cargo xtask invariants`、CI musl 静态编译与发布打包 |
| **Android / Meta Quest** | 已签名 `.apk`（手机 + Quest 专用版） | 统一 UI 远程桌面控制端、多标签终端（`pty://` + 内置 `russh` `0.54`）、纯 SDK Java/JNI `MediaProjection` + `AccessibilityService` 宿主胶水（`javac --release 11` + `d8` 打入 `classes.dex`）、文件下载、剪贴板、Git 登录、应用内检查更新 | **CI APK 构建、JDK 17 `javac`/`d8`/`aapt2` 与 `xtask check` 通过；尚未在 Android / Quest 真机运行验证** |
| **iOS / iPadOS** | 未签名 `.ipa` + XCFramework | 统一 UI 远程桌面控制端、VideoToolbox H.264 硬件解码、多标签终端（`pty://` + 内置 `russh` `0.54`）、`UIPasteboard`、文件下载、Git 登录 | **CI Xcode 构建与 `xtask check` 通过；尚未在 iOS 真机运行验证**。受系统限制不支持第三方输入注入，ReplayKit 录屏扩展尚未随包提供 |
| **无 OS 裸机 / WASM** | `#![no_std]` 零分配库 `rf-bare` + `rustflows bridge` | COBS+CRC32C、X25519/ChaCha20-Poly1305 1-RTT 双向指纹认证、UART/GPIO/HID/MMIO/OLED/固件监视器、CH9329 硬件 USB-HID（BIOS/UEFI 零代码控制） | **通过 `thumbv7em-none-eabihf`（ARM Cortex-M）、`riscv32imc-unknown-none-elf`（RISC-V）与 `wasm32-unknown-unknown`（WASM）编译与端到端加密回环实测** |

### 外部边界说明

以下事项属于外部依赖或硬件条件，本仓库无法代为完成：
1. **Apple Developer ID 付费签名与公证**（当前 macOS 发布使用固定 Identifier 的 ad-hoc 签名）；
2. **未连接的 Linux 桌面、Android、Meta Quest 与 iOS 物理真机端到端实测**；
3. **第三方独立安全审计机构出具的正式审计报告**。

## 性能基准（`cargo xtask bench`）

在 `Intel Core i7-9750H @ 2.60GHz`（12 线程，macOS 15.8.1 `x86_64`，Rust 1.96.1 `--release`）上的实测结果：

| 项目 | 实测结果 |
|---|---|
| `RFT2` 1080p 关键帧（Smart q=80） | 编码 `27.67 ms` / 解码 `17.50 ms` / 均值 `506.4 KiB` |
| `RFT2` 1080p 5% 局部增量帧（编码+解码） | `2.13 ms` / 均值 `11.4 KiB` |
| `bgra_to_nv12` 1080p BT.709 | `9.23 ms` |
| `nv12_to_bgra` 1080p BT.709 | `15.36 ms` |
| `IMA-ADPCM` 48 kHz 立体声 20 ms（编+解） | `22.21 us` / 线长 `967 B`（压缩比 `3.97x`） |
| `TLS 1.3` 回环（RTT / 吞吐） | `51.8 us` / `1251.7 MiB/s` |
| `SmStream`（SM4-128-CTR + HMAC-SM3） | 加密 `63.9 MiB/s` / 解密 `63.6 MiB/s` |
| `QUIC`（`quinn-proto`）回环（RTT / 吞吐） | `11.82 ms` / `78.6 MiB/s`（RTT 含同步驱动 `1..=5 ms` 轮询超时） |

## 架构与目录结构

```text
rustflows/
├── Cargo.toml                  # 工作区清单与统一 lint（纯逻辑 crate 禁止 unsafe）
├── Cargo.lock                  # 锁定依赖版本
├── deny.toml                   # 依赖许可证与来源策略（475 个外部 crate：0 缺失、0 GPL/AGPL）
├── apps/rustflows/             # 单一程序入口（controller / agent / server / service / cli / 移动 FFI）
├── crates/
│   ├── rf-bare/                # 无操作系统裸机与 WASM 的 #![no_std] 零分配协议核心 + CH9329 HID（sans-IO）
│   ├── rf-fabric/              # 多设备常驻连接池、AI/SI 权限租约与接管、fabric.toml 编排、视觉对比与 CDP（零 UI）
│   ├── rf-rattle/              # Anthropic Rattle 跨后端强兼容引擎（.rt 转译、AnTT 契约降级、Bazel 导出与沙盒运行，零 UI）
│   ├── rf-proto/               # 线格式、能力、版本协商与分帧上限（sans-IO）
│   ├── rf-core/                # 会话状态机、授权、输入租约与看门狗（sans-IO）
│   ├── rf-input/               # USB HID、按键账本与输入路由（sans-IO）
│   ├── rf-kvm/                 # 多显示器拓扑、吸附与越边状态机（sans-IO）
│   ├── rf-codec/               # RFT1/RFT2 图块编解码、BT.601/709 色彩转换、IMA-ADPCM（sans-IO）
│   ├── rf-terminal/            # VT 终端网格与转义解析（sans-IO）
│   ├── rf-ssh/                 # SSH 端点验证与无 shell 参数数组命令构造（sans-IO）
│   ├── rf-transfer/            # 剪贴板与文件分块/SHA-256 校验规则（sans-IO）
│   ├── rf-route/               # 路径候选评分、迟滞冷却与安全上下文迁移守卫（sans-IO）
│   ├── rf-account/             # 账号、管理员验签、策略版本、防回滚与设备撤销（sans-IO）
│   ├── rf-crypto-policy/       # INTL / CN / 混合密码 profile 与抗降级协商（sans-IO）
│   ├── rf-git-control/         # 安全远端 URL/仓库名校验、一次性邀请账本与快照同步（sans-IO）
│   ├── rf-platform-api/        # 平台能力、权限与音视频/输入 trait（sans-IO）
│   ├── rf-link/                # TLS 1.3、指纹固定、P2P 打洞、盲中继、SM2/SM3/SM4、钥匙串/SAS/QR、quinn-proto QUIC
│   ├── rf-session/             # 会话引擎、rf-route 智能回退、剪贴板/文件/终端/音频/系统控制与 SSH 隧道
│   ├── rf-git-provider/        # GitHub / Gitee / GitLab / 自建 Gitea & Forgejo 适配器
│   ├── rf-personal/            # 多账号私有仓库目录、共享仓库、Ed25519 策略执行与 Git Issue 通道
│   ├── rf-platform/            # 按编译目标选择 rf-sys-* 与跨系统快捷键/DPAPI/服务封装
│   ├── rf-sys-{mac,win,linux,android,ios}/  # 各平台 FFI 边界（unsafe 仅集中于此）
│   ├── rf-ui-core/             # 与渲染无关的声明式 View（含 VideoGrid / TerminalView）
│   ├── rf-ui/                  # 统一 winit + wgpu + glyphon GPU UI
│   ├── rf-plugin/              # 静态插件宿主与生命周期管理
│   └── rf-testkit/             # 协议分帧测试工具
├── plugins/
│   ├── rf-plugin-desktop/      # 远程桌面（单屏放大 + 4 路并发宫格 + 声音 + 文件浏览）
│   ├── rf-plugin-kvm/          # 设备中心、软件 KVM、统一键位、账号策略与配对二维码设置
│   ├── rf-plugin-terminal/     # 多标签终端（桌面 PTY/OpenSSH + 移动 PTY/russh）
│   ├── rf-plugin-transfer/     # 剪贴板与文件接收设置
│   ├── rf-plugin-rattle/       # Rattle 语言跨后端强兼容设置页与 `rustflows rattle` 子命令
│   └── rf-plugin-diagnostics/  # 协议核心自检（selftest）与诊断页
├── packaging/                  # macOS Universal DMG、Windows Inno Setup、Linux .deb 与 Android Java/Quest/iOS 打包模板
└── xtask/                      # 多平台编译预设、交叉检查、打包、不变量校验与基准测试
```

## 安全与工程不变量

1. **纯逻辑隔离（21 项不变量）**：`rf-bare`、`rf-proto`、`rf-core`、`rf-input`、`rf-kvm`、`rf-codec`、`rf-terminal`、`rf-ssh`、`rf-transfer`、`rf-route`、`rf-account`、`rf-crypto-policy`、`rf-git-control` 与 `rf-platform-api` 共 14 个 crate 禁止 `unsafe`，且不依赖异步运行时、网络库、UI 或平台层；`rf-fabric` 与 `rf-rattle` 不链接 UI 与 Tokio；`rf-terminal` 不反向依赖 `rf-ssh`；`linux-headless` 不链接 UI；移动预设不含 `server` / `cli`（由 `cargo xtask invariants` 强制校验）。
2. **零信任传输**：禁止 0-RTT、禁止静默 TOFU、禁止明文回退；已知设备强制校验完整 SPKI SHA-256 指纹，首次连接核对 6 位验证码 / SAS 短认证码；中继只转发密文。
3. **凭据不入库**：设备私钥默认以 `0600` 文件保存在本机（可选迁入 macOS Keychain / Linux Secret Service / Windows DPAPI），访问令牌与中继口令永不写入 Git 仓库或日志。
4. **许可证审计**：[deny.toml](deny.toml) 仅允许 `Apache-2.0`、`Apache-2.0 WITH LLVM-exception`、`MIT`、`BSD-2-Clause`、`BSD-3-Clause`、`ISC`、`Unicode-3.0`、`Zlib`，以及 `IJG`（`jpeg-encoder 0.7.1`）与 `CDLA-Permissive-2.0`（`webpki-roots 1.0.12`）。全部 475 个外部依赖已通过 `cargo metadata` 严格 SPDX 解析校验，无 GPL/AGPL/LGPL，无缺失许可证。

## 构建、测试与基准

```bash
# 架构不变量、全工作区 clippy（零警告）与全部单元/模糊回归测试
cargo xtask invariants
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 运行无 criterion 的 release 性能基准
cargo xtask bench

# 查看并检查全部平台编译预设 / 打包发布产物
cargo xtask matrix
cargo xtask check macos ios android quest
cargo xtask dist [平台...]
```
