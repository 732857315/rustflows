<p align="center">
  <img src="assets/icon.svg" width="108" height="108" alt="RustFlows Logo">
</p>

# RustFlows

RustFlows 是一个使用 Rust 编写的跨平台远程桌面、软件 KVM 与无图形终端控制系统。macOS、Windows、Linux（含无图形服务器）、Android、iOS 以及 Meta Quest（Horizon OS）共用同一个程序（[apps/rustflows](apps/rustflows)），仅通过目标三元组与 Cargo feature 组合产出各平台二进制或库。

## 直接下载安装（GitHub Releases）

前往 [Releases 页面](https://github.com/732857315/rustflows/releases/latest) 直接下载对应平台安装包：

| 平台 | 推荐安装包 | 说明 |
|---|---|---|
| **Windows (64位)** | `rustflows-v*-windows-x86_64-setup.exe` | 双击向导安装，免 UAC、自动建桌面/开始菜单快捷方式、卸载自动清理启动项、支持应用内静默自动更新 |
| **macOS 通用版（M1–M4 + Intel）** | `rustflows-v*-macos.dmg` | 通用二进制（Universal `arm64 + x86_64`），双击把 `RustFlows.app` 拖入「应用程序」即用；首次若提示“无法验证开发者”，前往「系统设置 → 隐私与安全性」点「仍要打开」或执行 `xattr -cr /Applications/RustFlows.app` |
| **Linux (Ubuntu / Debian)** | `rustflows-v*-linux-x86_64.deb` | 双击安装或 `sudo apt install ./rustflows-v*-linux-x86_64.deb`（自带应用菜单图标） |
| **Android 手机 / 平板** | `rustflows-v*-android.apk` | 已签名 APK，支持多点触控、软键盘输入与应用内下载更新 |
| **Meta Quest 3 / VR 头显** | `rustflows-v*-quest.apk` | Horizon OS 空间大屏与手柄激光指针/双指缩放适配 |
| **iOS / iPadOS** | `rustflows-v*-ios-unsigned.ipa` | AltStore / SideStore / Sideloadly / TrollStore 直接侧载 |

## 核心能力

- **统一工作台与三态主题 GPU UI**：原生 `winit + wgpu + glyphon`，默认 **跟随系统**（并支持一键切换深色/浅色）、底部 Toast 通知、全局 `⌘1..5` 切页与 `⌘V/⌘C` 剪贴板快捷键；首页 **工作台** 聚合本机 IP/设备指纹一键复制、统一快速直连（一键发起远程桌面 / KVM / SSH）、支持管理数十台设备的筛选/搜索卡片，以及分组标签式 **设置** 页。
- **高画质远程桌面（2K + 4:4:4 混合编码 + 远程文件浏览 + 防窥黑屏）**：多会话顶部标签切换、单屏放大与最多 **4 路并发 2×2 宫格视图**、实时路径/编码/分辨率/FPS 状态栏、多显示器一键切换、自适应/1:1 缩放、本地只读锁、一键发送 `Ctrl+Alt+Del` / 锁屏、PNG 截图、内联 **远程文件浏览器与 SHA-256 校验下载**、`Ctrl+Alt+F` / `F11` 全屏切换；支持 2K（2560px）`RFT2` 4:4:4 色彩保真混合编码（动态 JPEG + 静止无损 LZ4 精修）、macOS/iOS 硬件 VideoToolbox H.264、GPU 自适应降采样与 CAS 锐化、交互态自动隐藏本机光标消除双重鼠标。
- **软件 KVM 与无缝切屏双模式**：支持两种跨机控制模式——① **本地直控**（多机同桌，越边即切键鼠）；② **无缝切屏**（电脑不在身边时，鼠标越过排列边缘直接无黑闪全屏接管对端画面，3 秒自动隐藏顶栏，预热画面与缓存实现毫秒级往返切回，自动泊停本地冻结光标杜绝双鼠标）；内置多显示器拖拽吸附排列、防卡键按键账本与看门狗、Mac 与 Windows/Linux 间自动互换 `⌘` / `Ctrl`。
- **隐私黑屏防窥与解除控制自动熄屏**：被控端可独立配置「被远端控制时自动黑屏隐藏本机屏幕」与「远端解除控制后自动熄灭物理屏幕」，控制端远程桌面 / KVM 顶栏也可一键实时开关（Windows 使用 `WDA_EXCLUDEFROMCAPTURE` 分层黑幕 + 低级物理输入护盾，macOS 使用 CoreGraphics 零 LUT + `CGEventTap` 护盾 + `pmset` 熄屏，Linux 使用 `xrandr`/`xset`）；重新连接时自动先挂起黑屏再唤醒显示管线，且本机随时可通过 `Ctrl+Alt+Esc`（Windows）或 `Control+Option+Esc`（macOS）紧急解除黑屏。
- **零服务器跨公网互联（直连 → P2P 打洞 → 中继 → Git 兜底）**：全程 TLS 1.3 + 公钥指纹（SPKI SHA-256）固定；自动按优先级选择路径：
  1. **局域网 / VPN / 公网 IPv6 双栈直连**（`直连`）；
  2. **STUN + Git Issue 临时信令 + UDP 双向打洞**（`P2P 打洞`，打通后自动关闭临时 Issue，零自建服务器、低延迟直连）；
  3. **可选零信任密文中继**（`rustflows server`，`中继`）；
  4. **Git Issue 评论端到端密文通道终极兜底**（`Git 通道`，打洞受对称 NAT/防火墙阻断且无中继时无缝接管同一个 Issue，高延迟保底可用，断开后自动关闭 Issue）。
- **多平台多账号冗余 Git 目录与快捷登录**：支持 **GitHub / Gitee / GitLab 及自建 Gitea / Forgejo / GitLab** 网页 OAuth / Device Flow 快捷登录与令牌管理，支持同时绑定多个账号与多个 Git 平台互为容灾备份（自动合并数十台设备目录，单平台异常不中断）；支持**跨账号共享仓库**（如 `alice/rustflows-team`），在 Git 平台增删协作者权限即可控制不同账号间互联（共享仓库设备默认仍需本机同意，绝不静默自动授权）。
- **多标签 SSH 终端与独立无界面被控端**：内置原生 VT 终端模拟与桌面 OpenSSH 直连，支持最多 **8 路并发会话标签**、持久化主机簿、自动扫描 `~/.ssh/config` 别名、鼠标滚轮与 `Shift+PgUp/PgDn` 历史回看、一键复制屏幕、常用命令快捷栏；支持独立无图形 `rustflows agent`（`linux-headless` musl 静态构建，零 UI 依赖）与仅限本机回环（`127.0.0.1` / `::1`）的 `--ssh-forward` 转发，终端页输入 `user@rf://地址或指纹` 即可经加密路径/P2P/中继/Git 兜底登录远端 `sshd` 并保留 OpenSSH `known_hosts` 独立主机密钥校验。
- **剪贴板与文件传输**：会话中双向同步文本剪贴板（防回声）；将文件拖入窗口即可分块传输并逐块 + 整文件 SHA-256 校验，自动清洗跨系统非法文件名且不覆盖已有文件。
- **防误触控制与同账号远程设备设置管理**：敏感操作（暂停共享、断开活跃会话、发送 `Ctrl+Alt+Del` / 锁屏、退出账号、移除共享仓库）均采用二次确认防误触；支持远程桌面新连接默认只读保护与软件 KVM 屏幕越边防误触延时（默认 `120ms`）及一键锁定本机；同一 Git 账号下的设备在目标端显式开启 **「允许同账号设备远程修改本机设置」**（默认关闭，跨账号不可访问）后，可直接远程修改对方的隐私防窥/剪贴板/文件/开机自启/越边延时/中继地址等设置并产生本机审计提示。
- **默认开机自启、路径自愈与自动状态恢复更新**：桌面端首次运行默认开启用户级开机自启（Windows 无黑窗 GUI 子系统，移动/安装到 `/Applications/RustFlows.app` 或 `Programs\RustFlows` 后自动同步最新启动路径）；配套 [ci.yml](.github/workflows/ci.yml) 与 [release.yml](.github/workflows/release.yml) 每次推送/合并到 `main` 自动发布全平台原生安装包与 `SHA256SUMS`；桌面端默认开启**自动强制更新**（校验 `SHA256SUMS` 后原子替换可执行文件并自动保存/恢复原有页面与活跃远程会话），亦支持命令行 `rustflows check-update --apply`。

## 快速上手

需要 Rust 1.96+（参见 [rust-toolchain.toml](rust-toolchain.toml)）。

### 1. 打开统一控制端界面（同时包含桌面、KVM、终端与设置）

```bash
cargo run -p rustflows
```

常用操作与快捷键：
- 局域网与跨公网直连：在 **工作台** 输入对方 IP、64 位设备指纹或 `user@host`，即可一键启动远程桌面、键鼠共享或 SSH；首次连接陌生设备核对双方 6 位验证码。
- 本人设备免配对与跨账号协作：本机已用 `gh` 或 `git` 登录 GitHub/Gitee/GitLab 时自动识别；也可在 **设置 → 账号与协作** 中粘贴令牌、接入自建 Gitea / Forgejo / GitLab，或添加**跨账号共享仓库**（例如 `alice/rustflows-team`）实现不同账号间的安全互联。
- 快捷键：`⌘1..5`（Windows/Linux 为 `Ctrl+1..5`）切换页面，输入框支持 `⌘V/⌘C` 粘贴复制与 `⌘Backspace`/`Ctrl+U` 清空；远程桌面全屏按 `Ctrl+Alt+F` 或 `F11`；软件 KVM 紧急回到本机按 `Control+Option+Esc`（macOS）或 `Ctrl+Alt+Esc`。

### 2. 启动零信任密文中继服务器（跨公网 / NAT 穿透兜底）

```bash
# 推荐通过环境变量提供访问口令，避免出现在进程命令行参数中
RUSTFLOWS_RELAY_TOKEN="your-shared-secret" cargo run -p rustflows -- server --listen 0.0.0.0:47800
```

在各设备的 **设置 → 跨网中继（可选）** 中填入中继地址与口令即可；设备会自动通过 Git 私有仓库同步中继地址（访问口令仅保存在本机 `0600` 文件中，绝不上传 Git）。

### 3. 启动独立无界面被控端（Linux 服务器 / 后台服务）

```bash
# 默认仅允许同账号设备或本地白名单接入；显式开启本机回环 SSH 转发
cargo run -p rustflows -- agent \
  --port 47803 \
  --relay relay.example.com:47800 \
  --ssh-forward 127.0.0.1:22
```

控制端在 **终端** 页输入 `user@rf://192.168.1.20:47803`（局域网直连）或 `user@rf://<64位设备指纹>`（经中继）即可通过加密隧道连接。如确实需要允许未经交互确认的新设备，必须由本地管理员显式附加 `--unattended` 或 `--allow-fingerprint <指纹>`。

### 4. 查看构建信息、协议自检与离屏截图

```bash
cargo run -p rustflows -- info
cargo run -p rustflows -- selftest
cargo run -p rustflows -- snapshot preview.png --page desktop --size 960x640 --dark
```

## 平台支持与当前状态

| 平台 | 产物类型 | 当前已实现 | 验证与已知边界 |
|---|---|---|---|
| **macOS** | 通用 `.dmg`（`arm64 + x86_64`）+ `.tar.gz` | 控制端、被控端、中继、CGDisplayStream 采集、VideoToolbox H.264、2K 4:4:4 RFT2、CGEventTap/Post KVM、无缝切屏、零 LUT 隐私黑屏 + 自动熄屏/唤醒、剪贴板、OpenSSH | 真机与 Windows 双向互联实测通过；需授予辅助功能与屏幕录制权限；开源发布使用 ad-hoc 签名 |
| **Windows** | Inno Setup `.exe` 安装向导 + `.zip` | 控制端、被控端、中继、每显示器 DPI 感知多屏、GDI 采集、2K 4:4:4 RFT2、SendInput + 低级钩子 KVM、无缝切屏、WDA 隐私黑屏 + 自动熄屏/唤醒、剪贴板、OpenSSH、无黑窗 GUI 子系统 | 真机与 macOS 双向互联实测通过；高权限 UAC 窗口可通过设置页一键管理员重启；暂用 RFT2 智能混合编码（Media Foundation H.264 预留） |
| **Linux 桌面** | `.deb` 安装包 + `.tar.gz` | 控制端、被控端、中继、动态加载 X11（XRandR 多屏、XGetImage 采集、XTest 注入、全局捕获）、xrandr/xset 隐私黑屏与熄屏/唤醒、X11/Wayland 剪贴板、OpenSSH | CI 构建与换算单测通过，尚未在 Linux 真机联调；Wayland Portal 采集注入与 VA-API 预留 |
| **Linux 无图形** | 静态可执行文件（musl `.tar.gz`） | 独立 `agent`、受限回环 `--ssh-forward`、`server` 中继，**零 UI 依赖** | 通过 `cargo xtask invariants` 与 CI musl 静态编译 |
| **Android / Meta Quest** | 已签名 `.apk`（手机/平板 + Quest 专用版） | 统一 UI 远程桌面控制端（多点触控、软键盘中文输入、手柄激光指针、Horizon OS / Quest 识别与 1.25× 缩放、文件下载、剪贴板、Git 登录、应用内检查更新） | CI 构建与 `xtask check` 通过；作为被控端反控手机屏幕（MediaProjection + 无障碍）与内置纯 Rust SSH 预留 |
| **iOS / iPadOS** | 未签名 `.ipa` + XCFramework | 统一 UI 远程桌面控制端、**VideoToolbox H.264 硬件解码**、多点触控与软键盘、**UIPasteboard 剪贴板**、文件下载、Git 登录、Safari 更新跳转 | CI 真机 Xcode 构建与 `xtask check` 通过；系统限制不支持被控注入，ReplayKit 与内置 SSH 预留 |

**尚未实现的产品域**：QUIC 多路传输与路径热迁移、国密 TLCP / SM2 / SM3 / SM4、远程音频、图片/文件剪贴板、多台真机跨网联调及外部安全审计。

## 架构与目录结构

```mermaid
flowchart LR
    UI["rf-ui (winit + wgpu + glyphon)"] --> UICore["rf-ui-core"]
    UICore --> Plugin["rf-plugin 静态插件宿主"]
    Plugin --> Desktop["rf-plugin-desktop"]
    Plugin --> Kvm["rf-plugin-kvm"]
    Plugin --> Term["rf-plugin-terminal"]
    Plugin --> Transfer["rf-plugin-transfer"]
    Desktop & Kvm & Transfer --> Session["rf-session 会话与隧道"]
    Term --> Ssh["rf-ssh / rf-terminal"]
    Term --> Session
    Session --> Core["rf-core / rf-proto / rf-input / rf-kvm (sans-IO)"]
    Session --> Link["rf-link (TLS 1.3 直连 + 盲中继)"]
    Desktop & Kvm --> Personal["rf-personal + rf-git-provider"]
    Session & Desktop & Kvm --> Platform["rf-platform → rf-sys-*"]
```

```text
rustflows/
├── Cargo.toml                  # 工作区清单与统一 lint（纯逻辑 crate 禁止 unsafe）
├── Cargo.lock                  # 锁定依赖版本
├── deny.toml                   # 依赖许可证与来源检查
├── apps/rustflows/             # 单一程序入口（controller / agent / server / cli / 移动 FFI）
├── crates/
│   ├── rf-proto/               # 线格式、能力、版本协商与分帧上限（sans-IO）
│   ├── rf-core/                # 会话状态机、授权、输入租约与看门狗（sans-IO）
│   ├── rf-input/               # USB HID、按键账本与输入路由（sans-IO）
│   ├── rf-kvm/                 # 多显示器拓扑、吸附与越边状态机（sans-IO）
│   ├── rf-codec/               # 64×64 增量图块 + LZ4 无损编解码（sans-IO）
│   ├── rf-terminal/            # VT 终端网格与转义解析（sans-IO）
│   ├── rf-ssh/                 # SSH 端点验证与无 shell 参数数组命令构造（sans-IO）
│   ├── rf-transfer/            # 剪贴板与文件分块/SHA-256 校验规则（sans-IO）
│   ├── rf-link/                # TLS 1.3 直连、指纹固定、6 位承诺验证码、STUN/UDP P2P 打洞与盲中继
│   ├── rf-session/             # 会话引擎、双栈监听、直连/P2P/中继/Git 智能回退、剪贴板/文件与受限 SSH 隧道
│   ├── rf-git-provider/        # GitHub / Gitee / GitLab / 自建 Gitea & Forgejo 仓库与 Issue 适配器
│   ├── rf-personal/            # 私有仓库设备目录、跨账号共享仓库、Git Issue 打洞信令与密文通道兜底
│   ├── rf-platform-api/        # 平台能力、权限与音视频/输入 trait
│   ├── rf-platform/            # 按编译目标选择 rf-sys-* 与跨系统快捷键适配
│   ├── rf-sys-{mac,win,linux,android,ios}/  # 各平台 FFI 边界（unsafe 仅集中于此）
│   ├── rf-ui-core/             # 与渲染无关的声明式 View（含 VideoGrid）
│   ├── rf-ui/                  # 统一 winit + wgpu + glyphon GPU UI
│   ├── rf-plugin/              # 静态插件宿主与生命周期管理
│   └── rf-testkit/             # 协议分帧测试工具
├── plugins/
│   ├── rf-plugin-desktop/      # 远程桌面（单屏放大 + 4 路并发宫格）
│   ├── rf-plugin-kvm/          # 软件 KVM、屏幕排列与中继/Git 账号设置
│   ├── rf-plugin-terminal/     # OpenSSH 终端与 user@rf:// 隧道
│   ├── rf-plugin-transfer/     # 剪贴板与文件接收设置
│   └── rf-plugin-diagnostics/  # 协议核心自检（selftest）与诊断页
├── packaging/                  # macOS Universal DMG、Windows Inno Setup、Linux .deb 与 Android/Quest/iOS 打包模板
└── xtask/                      # 多平台编译预设、交叉检查、打包与架构不变量校验
```

## 安全与工程不变量

1. **纯逻辑隔离（sans-IO）**：`rf-proto`、`rf-core`、`rf-input`、`rf-kvm`、`rf-codec`、`rf-terminal`、`rf-ssh`、`rf-transfer` 与 `rf-platform-api` 禁止 `unsafe`，且不依赖异步运行时、网络库、UI 或平台层（由 `cargo xtask invariants` 强制校验）。
2. **零信任传输**：禁止 0-RTT、禁止静默 TOFU、禁止明文回退；已知设备强制校验完整 SPKI SHA-256 指纹，首次连接通过 TLS 导出密钥 + Commit-Reveal 6 位验证码核对；中继只转发密文。
3. **防卡键与最小权限**：被控端维护按键账本与看门狗，断线、失焦或宫格切换焦点时全部释放；只读会话的输入在被控端强制丢弃；SSH 转发在类型层拒绝任何非回环目标（仅允许 `127.0.0.1` / `::1`），且不绕过 OpenSSH `known_hosts` 校验。
4. **凭据不入库**：设备私钥、手动访问令牌与中继口令均以 `0600` 权限仅保存在本机，永不写入 Git 仓库或日志。

## 构建、测试与打包

```bash
# 运行架构不变量检查、全工作区 clippy 与测试
cargo xtask invariants
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# 查看并检查全部平台编译预设
cargo xtask matrix
cargo xtask check macos ios android quest

# 安装交叉链接工具（zig / cargo-zigbuild）并打包发布产物到 dist/
cargo xtask tools
cargo xtask dist [平台...]
```
