# RustFlows 最终产品架构说明

RustFlows 是一个使用 Rust 实现的跨平台设备协作、远程控制与多计算机管理系统。macOS、Windows、Linux、Android、iOS 以及 Meta Quest 等运行 Horizon OS 的头显共用同一个程序，平台之间只有编译选项不同（§3.1）。它在统一帐号、权限和路由体系中提供：

- RustDesk 类远程桌面。
- Deskflow 类软件 KVM。
- 单屏、多屏、多显示器和多设备宫格。
- SSH 与其他无图形终端控制。
- GitHub/Gitee 私有仓库驱动的私人帐号与多设备管理。
- LAN、P2P 打洞、Relay、TCP 外层和动态路由调度。
- 国际密码套件、标准国密 profile、算法敏捷和经过评审的可选复合密码能力。

**文档状态：最终产品架构基线 v0.5（v0.4 加单一程序多平台）。已开始编码，见 §3.2。**

本文直接描述完整最终产品，**不设置 MVP、功能优先级、功能非目标或故意延期的交付阶段**。工程上的模块拆分、依赖关系和并行验证不代表裁剪、推迟或降低任何需求。完整产品发布验收必须覆盖本文全部目标能力。

当前没有可用的产品功能。已实现的只有协议、输入与会话核心的纯逻辑代码、单一程序骨架及其测试（§3.2）；没有执行过兼容性、性能、安全或互通测试。所有平台能力和性能结论均须以实际测试为准。

## 1. 完整产品范围

| 产品域 | 完整能力 |
|---|---|
| 远程桌面 | 屏幕采集、硬件/软件编解码、远程输入、窗口/全屏、多显示器、锁屏与显示变化处理 |
| 软件 KVM | 一套物理键鼠跨设备，越边/热键切换、统一屏幕拓扑、DPI 映射、剪贴板和断线清理 |
| 多设备视图 | 多路独立视频、宫格、活动图块、按视图订阅分辨率/帧率/质量 |
| 无图形控制 | 标准 SSH、终端模拟、PTY、窗口大小同步、SFTP 接口、串口/IPMI 等独立适配能力 |
| 帐号与设备 | 私人/组织帐号、多计算机、设备组、标签、能力、撤销、按机器覆盖配置 |
| Git 控制面 | GitHub/Gitee/本地及自托管 Git 仓库，版本化设备目录、ACL、策略、邀请和审计历史 |
| 网络与路由 | LAN、STUN、P2P 打洞、实时 rendezvous、Relay、TCP 外层、路径迁移和策略调度 |
| 安全 | 设备配对、SSH 主机认证、能力授权、端到端加密、国密、抗降级、抗回滚和密钥轮换 |
| 辅助数据 | 文本/文件剪贴板、文件传输、远程音频，全部纳入统一能力授权与背压模型 |
| 可观测性 | 连接路径、延迟、码率、设备状态、活动会话、审计元数据和诊断包 |

### 1.1 统一会话模型

所有功能都是同一产品模型中的会话类型，不是彼此独立的工具：

```text
Account
 └─ Device
     ├─ Display[]
     ├─ Capability[]
     ├─ Session[]
     │   ├─ DesktopSession
     │   ├─ KvmSession
     │   ├─ TerminalSession
     │   ├─ TransferSession
     │   └─ AudioSession
     └─ Path[]
         ├─ LanPath
         ├─ P2pPath
         ├─ RelayPath
         └─ TcpEncapsulatedPath
```

同一设备可以同时作为控制端和被控端。每个被控设备默认只有一个活动输入控制者，但可拥有多个经授权的只读观看者、独立终端和传输会话。所有输入广播和多控制端抢占都必须由明确策略开启。

### 1.2 产品设计不变量

1. 产品核心、协议、状态机、权限、输入模型、拓扑、媒体调度和路由策略由项目自有。
2. 被控端（agent 角色）以独立进程运行，不依赖控制端 UI；只含 agent 的编译配置不链接任何 UI 框架，可在无图形环境运行（由 `cargo xtask invariants` 检查）。
3. 协议核心采用 sans-IO 设计，不依赖 Tokio、QUIC、Git 提供商或 UI 的具体类型。
4. 所有会话共享设备身份、帐号策略、能力授权、审计和路径选择。
5. Relay、Rendezvous、STUN、Git 仓库和 Git 提供商均不是设备身份的最终信任锚。
6. 路径变化不改变设备身份、权限或密码 profile。
7. 所有来自网络的视频、终端、光标、剪贴板、文件和 Git 配置都是不可信输入。
8. 不实现隐藏控制、权限绕过、静默证书替换、明文回退或自制密码算法。
9. CPU、GPU、硬件编解码和不同网络传输都是同一产品的可替换实现，不是功能删减手段。
10. 完整产品验收前，任何缺失能力都不能用“非目标”解释。

## 2. 最终总体架构

```mermaid
flowchart TB
    subgraph Client[控制端]
        UI[统一 UI<br/>设备、帐号、拓扑、桌面、终端、路由]
        UICore[UI ViewModel]
        Sessions[会话与能力核心<br/>sans-IO]
        Account[帐号与策略核心]
        Route[路径调度器]
        Input[窗口输入与全局 KVM 输入]
        Media[视频解码与呈现<br/>CPU + GPU]
        Terminal[VT 终端与 SSH 客户端]
        Net[端到端网络核心<br/>QUIC / TLS / TCP]
        UI --> UICore --> Sessions
        Account --> Sessions
        Sessions --> Route --> Net
        Input --> Sessions
        Net --> Media --> UI
        Terminal --> Net
        Terminal --> UI
    end

    subgraph Agent[被控端]
        AgentPolicy[授权、能力、按键账本、看门狗]
        AgentNet[端到端网络端点]
        Capture[多显示器采集]
        Encode[硬件/软件编码]
        Inject[输入注入]
        Headless[Headless 状态与受限 SSH 转发]
        Data[剪贴板、文件、音频]
        AgentNet <--> AgentPolicy
        AgentPolicy --> Capture --> Encode --> AgentNet
        AgentPolicy --> Inject
        AgentPolicy --> Headless
        AgentPolicy --> Data
    end

    Git[GitHub / Gitee / 私有 Git<br/>版本化控制面]
    Rendezvous[实时信令与候选交换]
    STUN[STUN 地址发现]
    Relay[Relay 密文转发]
    SSHD[标准 sshd]

    Account <--> Git
    Route <--> Rendezvous
    Route <--> STUN
    Net <--> AgentNet
    Net <--> Relay
    Relay <--> AgentNet
    Headless --> SSHD
    Terminal --> SSHD
```

## 3. 最终代码与所有权边界

```text
rustflows/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── deny.toml
├── crates/
│   ├── rf-proto/             # 线格式、能力、版本、帧与终端元数据（sans-IO）
│   ├── rf-core/              # 会话、授权、租约、看门狗和状态机（sans-IO）
│   ├── rf-input/             # HID、键盘布局、按键账本和输入路由（sans-IO）
│   ├── rf-kvm/               # 桌面拓扑、屏幕吸附和越边状态机（sans-IO）
│   ├── rf-codec/             # 64×64 增量图块 + LZ4 无损编解码（sans-IO）
│   ├── rf-terminal/          # VT 网格、转义解析和有界滚动缓冲区（sans-IO）
│   ├── rf-ssh/               # SSH 端点验证、参数数组命令构造与信任模型（sans-IO）
│   ├── rf-transfer/          # 剪贴板与文件分块/校验规则（sans-IO）
│   ├── rf-link/              # TLS 1.3 直连、零信任密文中继与会合（RelayServer/RelayStandby）、6 位验证码
│   ├── rf-session/           # 被控端/控制端会话、直连优先/中继回退、剪贴板/文件与受限 SSH 回环隧道
│   ├── rf-git-provider/      # GitHub / Gitee / GitLab / 自建 Gitea & Forgejo 适配器与本机凭据复用
│   ├── rf-personal/          # 个人模式：私有仓库设备目录、中继发现与同账号免确认互信
│   ├── rf-platform-api/      # 平台能力、权限、采集/编解码/输入抽象
│   ├── rf-platform/          # 按编译目标选择 rf-sys-* 后端与跨系统快捷键适配
│   ├── rf-sys-mac/           # macOS FFI（CGDisplayStream、VideoToolbox H.264、CGEventTap/Post、NSPasteboard）
│   ├── rf-sys-win/           # Windows FFI（DPI 多屏、GDI 采集、SendInput、低级钩子、剪贴板）
│   ├── rf-sys-linux/         # Linux 动态加载 X11（XRandR、XGetImage、XTest、全局捕获）与 X11/Wayland 剪贴板
│   ├── rf-sys-android/       # Android / Meta Quest（Horizon OS）设备识别与 NDK 能力边界
│   ├── rf-sys-ios/           # iOS / iPadOS（VideoToolbox H.264 硬解、UIPasteboard 剪贴板）
│   ├── rf-ui-core/           # 与渲染器无关的声明式 View（含视频宫格与终端模型）
│   ├── rf-ui/                # 统一 winit + wgpu + glyphon UI（深色模式、多设备宫格、全屏与离屏截图）
│   ├── rf-plugin/            # 静态插件宿主、页面/设置/命令路由与生命周期
│   └── rf-testkit/           # 协议分帧测试工具
├── apps/
│   └── rustflows/            # 唯一程序：controller、agent（独立无界面）、server（密文中继）、cli 按 feature 组合
├── plugins/                  # 静态装配的产品功能插件
│   ├── rf-plugin-desktop/    # 远程桌面（单屏放大 + 最多 4 路并发宫格视图）
│   ├── rf-plugin-kvm/        # 软件 KVM、屏幕拖拽排列与中继/Git 账号设置
│   ├── rf-plugin-terminal/   # SSH 终端（标准直连 + 经 RustFlows 隧道 user@rf://）
│   ├── rf-plugin-transfer/   # 剪贴板与文件接收开关
│   └── rf-plugin-diagnostics/# 协议核心自检与诊断页
├── packaging/                # Android/Quest 清单、iOS 入口与 XcodeGen 模板等 App 外壳
└── xtask/                    # 平台编译预设、交叉检查、打包与不变量检查
```

纯逻辑 crate 禁止 unsafe。平台 unsafe 集中于 `rf-sys-*`，并维护所有权、线程、回调和生命周期说明。唯一例外是 `apps/rustflows/src/ffi.rs`：移动端 App 外壳调用的 C ABI 与 JNI 入口需要 `#[unsafe(no_mangle)]`，该模块只做字符串跨边界转换。产品业务代码不进入 UI 渲染层或插件宿主，也不直接依赖 GitHub/Gitee API 类型。

### 3.1 单一程序与编译配置

所有平台共用同一个 `rustflows` 程序（`apps/rustflows`）。平台之间只有三类编译选项不同：

- **目标三元组**：决定操作系统和架构。`rf-platform` 按目标自动选择 `rf-sys-*` 后端，上层代码不写平台判断。
- **cargo feature**：决定包含哪些角色和功能插件。
- **产物类型**：
  - 桌面为可执行文件；
  - Android 与 Meta Quest（Horizon OS）为 `cdylib`（`librustflows.so`），由 App 外壳加载；手机与头显使用同一份清单，运行时识别设备（§5.6）；
  - iOS 为 `staticlib`（`librustflows.a`），由 App 外壳链接。

  三者来自同一个 crate，移动端产物通过 `cargo rustc --crate-type` 生成，不另建 crate。

| feature | 内容 |
|---|---|
| `controller` | 控制端：统一 UI、远程桌面、宫格、KVM 源端、SSH 终端 |
| `plugin-desktop` 等 | 静态装配桌面、KVM、终端、传输、音频和诊断插件 |
| `agent` | 被控端，以独立进程运行（`rustflows agent`） |
| `server` | Rendezvous 与 Relay |
| `cli` | 命令行入口与管理子命令，仅桌面 |

平台预设维护在 `xtask/src/main.rs`：

| 预设 | 目标三元组 | feature | 产物 |
|---|---|---|---|
| macos | aarch64-apple-darwin、x86_64-apple-darwin | controller、agent、cli、全部桌面插件 | 可执行文件 |
| windows | x86_64-pc-windows-msvc、aarch64-pc-windows-msvc | controller、agent、cli、全部桌面插件 | 可执行文件 |
| linux | x86_64-unknown-linux-gnu、aarch64-unknown-linux-gnu | controller、agent、server、cli、全部桌面插件 | 可执行文件 |
| linux-headless | x86_64-unknown-linux-gnu、aarch64-unknown-linux-gnu | agent、server、cli、插件；无 UI 渲染依赖 | 可执行文件 |
| android | aarch64-linux-android、x86_64-linux-android、armv7-linux-androideabi | controller、agent、插件（KVM 仅目标端） | cdylib |
| quest | aarch64-linux-android | 与 android 相同；Horizon OS 由运行时识别 | cdylib |
| ios | aarch64-apple-ios、aarch64-apple-ios-sim、x86_64-apple-ios | controller、agent、插件（不含 KVM） | staticlib |

以下组合在编译期报错：
- 移动平台启用 `server` 或 `cli`；
- `controller` 没有 UI 实现；
- 一个角色都没有启用。

Android 默认最低 API 级别为 26（Android 8.0），可通过 `RUSTFLOWS_ANDROID_API` 修改；xtask 会从 `ANDROID_NDK_HOME` 或 `ANDROID_HOME/ndk/` 自动找到 NDK 链接器。

```text
cargo xtask matrix                      列出预设
cargo xtask check [平台...] --install   按预设对各平台做编译检查
cargo xtask build <平台> [--release]    产出该平台的可执行文件或库
cargo xtask invariants                  检查架构不变量
cargo xtask dist [平台...]              生成各平台的发布产物到 dist/
cargo xtask tools                       安装交叉链接工具（zig、cargo-zigbuild）
```

App 外壳只负责打包和调用库入口，不包含产品逻辑。外壳源码放在 `packaging/`：
- Android / Meta Quest：只有 `AndroidManifest.xml`。系统自带的 NativeActivity 直接加载 `librustflows.so`，没有 Java 代码，不需要 Gradle；清单中的 `com.oculus.supportedDevices` 与 `<layout>`（默认 1024×640dp 面板）是 Horizon OS 的 2D 面板声明，手机上不起作用；
- iOS：`main.m` 入口、C 头文件 `rustflows.h` 和 XcodeGen 工程模板 `project.yml.in`。

签名、权限声明和 ReplayKit 广播扩展随对应平台功能加入。

`cargo xtask dist` 的产物和链接方式：

| 平台 | 产物 | 链接方式 |
|---|---|---|
| macOS | `rustflows-<版本>-macos-universal`（arm64 + x86_64） | 系统链接器 + lipo |
| Windows | `rustflows-<版本>-windows-x86_64.exe` | Windows 主机用 MSVC；其他主机用 zig 链接 windows-gnu |
| Linux 桌面 | `rustflows-<版本>-linux-x86_64`（glibc ≥ 2.28） | Linux x86_64 主机用系统链接器；其他主机用 zig |
| Linux 无图形 | `rustflows-headless-<版本>-linux-x86_64-musl`（静态） | Rust 自带的 rust-lld，不需要外部工具 |
| Android | `rustflows-<版本>-android.apk`（arm64-v8a、x86_64） | NDK clang（含依赖中的 C 代码）；aapt2、zipalign、apksigner |
| Meta Quest | `rustflows-<版本>-quest.apk`（arm64-v8a） | 同 Android |
| iOS | `ios/RustFlows.xcframework`（真机 arm64；模拟器 arm64 + x86_64）及外壳源码 | 静态库 + lipo；依赖中的 C 代码（TLS 库 ring）需要 Xcode 的 iOS SDK |

工具说明：
- zig 与 cargo-zigbuild 按固定版本安装在 `target/tools/`，zig 安装包会校验官方 SHA-256。
- APK 默认用 Android SDK 的调试密钥签名。设置 `RUSTFLOWS_ANDROID_KEYSTORE`、`RUSTFLOWS_ANDROID_KEY_ALIAS` 和 `RUSTFLOWS_ANDROID_KEYSTORE_PASS` 后改用指定密钥，口令通过环境变量传递，不出现在命令行参数中。
- `dist/SHA256SUMS` 记录所有产物的校验和。
- 每个产物都包含 `info`（构建信息）和 `selftest`（协议核心自检）。桌面端是命令行子命令；移动端由外壳显示在界面上。

### 3.2 模块化插件与统一 UI

- `rf-plugin` 定义 `Plugin`、`Manifest`、`HostBuilder` 和 `Host`。插件通过清单声明稳定 ID、能力、成熟度和支持平台。
- 插件页面使用 `PageId` 和 `PageSpec`，按钮使用 `ActionId`，命令行使用 `CommandSpec`；宿主统一检查插件、页面和命令冲突，并拒绝不支持当前操作系统的插件。
- 页面只描述文本、徽章、卡片和操作，不直接持有 winit/wgpu 类型。`rf-ui-core` 负责导航与操作归属，`rf-ui` 统一负责窗口、输入、布局、文字、GPU 绘制和离屏截图。
- 插件具有 `start/tick/stop` 生命周期。宿主按注册顺序启动，定期驱动 tick，停止时逆序释放；任一插件启动失败会逆序回滚已启动插件。
- 所有产品插件都是 workspace 中的普通 crate，通过 cargo feature 静态编译，不加载未经认证的动态库。
- 桌面、KVM、终端、传输和音频插件在核心逻辑可用但未完成真实平台/网络端到端接入时保持 `NotImplemented`，不能因单元测试通过就标记整个产品域为 `Ready`。
- 诊断插件提供真实页面和 `selftest` 命令，所有编译预设显式选择应包含的插件；headless 构建只包含声明式 UI 数据模型，不链接 winit、wgpu 或 glyphon。

### 3.3 实现状态

| 部分 | 状态 |
|---|---|
| rf-proto、rf-input、rf-core、rf-kvm | 纯逻辑与测试已实现：分帧、能力、版本协商、HID、按键账本、输入路由、看门狗、会话状态机、多显示器拓扑与越边 |
| rf-platform、rustflows、xtask | 单一程序三大角色（`controller` / `agent` / `server`）均已实现；平台选择与运行时设备识别（含 Horizon OS）、编译预设、不变量检查、自检、移动端入口和全平台打包已实现 |
| rf-plugin、rf-ui-core、rf-ui | 静态插件宿主与统一 UI（winit + wgpu + glyphon）已实现：侧栏/标签栏导航、设备卡片、通知、设置、终端网格、屏幕排列、**多设备视频宫格（`VideoGrid`）**、**全屏切换（`Ctrl+Alt+F` / `F11`）**、深色模式、离屏截图 |
| rf-link（直连 + 密文中继） | TLS 1.3 设备连接、公钥指纹固定、首次连接 6 位验证码（导出密钥 + 承诺交换）、带优先级的逻辑通道，以及**零信任盲密文中继服务器（`rustflows server`）与直连优先/中继自动回退**（经端到端及恶意中继冒充拒绝测试） |
| rf-git-provider、rf-personal | 支持 **GitHub、Gitee、GitLab 及自建 Gitea / Forgejo / GitLab**；复用本机 git/gh 登录，私有仓库 `rustflows-account` 同步设备目录与中继地址（不含口令），同账号免确认互控；未用真实外部账号联调 |
| 独立被控端与受限 SSH 隧道 | `rustflows agent` 可在无图形 Linux（`linux-headless` musl 静态构建，零 UI 依赖）独立运行，支持直连+中继、同账号/白名单/显式 `--unattended` 审计，以及仅限本机回环（`127.0.0.1`/`::1`）的 `--ssh-forward` 转发；桌面终端页支持标准 SSH 与 `user@rf://地址或指纹`，均由 OpenSSH 独立校验 `known_hosts` |
| 远程桌面（rf-plugin-desktop、rf-session、rf-codec） | 支持**单屏放大与最多 4 路并发宫格视图**（仅活动图块接收键鼠输入，切换时自动释放按键，其余只读）；macOS（VideoToolbox H.264 + 图块）、Windows（GDI + 图块）、Linux X11（XGetImage + 图块）、iOS（VideoToolbox H.264 硬解观看）已接入；Windows/Linux 硬件编解码、HEVC/AV1 与码率自适应尚未接入 |
| 软件 KVM（rf-plugin-kvm） | macOS（CGEventTap/Post）、Windows（SendInput/低级钩子）、Linux X11（动态加载 XTest/XGrab）均已实现，支持多屏拖拽排列、越边、跨系统 ⌘/Ctrl 互换、直连+中继；Windows 与 Linux 后端通过跨平台单测与交叉 clippy，**尚未在真机运行** |
| 剪贴板与文件（rf-session、rf-transfer、rf-plugin-transfer） | 会话中双向同步文本剪贴板（macOS、Windows、Linux X11/Wayland、iOS UIPasteboard）；拖入窗口文件分块发送并做 SHA-256 校验与跨系统文件名清洗 |
| 尚未实现的能力 | UDP P2P 打洞/QUIC 传输、国密 TLCP/SM2/SM3/SM4、远程音频、图片/文件剪贴板、Wayland Portal 采集注入、Android 录屏与无障碍手势、移动端内置 SSH、多机真机联调与外部安全审计 |
| 全平台产物 | 2026-11-22 在 Intel Mac（macOS 15.8.1）上用 `cargo xtask dist` 生成了全部六类产物，验证情况见下表 |

| 产物 | 验证方式 | 是否在目标系统上运行过 |
|---|---|---|
| macOS 通用二进制 | 本机运行 `info`、`selftest`，7/7 通过 | x86_64 是；arm64 否 |
| Windows exe | PE32+ 控制台程序；只导入 KERNEL32、ntdll 和 Windows 10 起自带的 UCRT | 否 |
| Linux glibc | 依赖 libc、libpthread、libdl，所需 glibc 最高 2.28 | 否 |
| Linux musl | static-pie，无动态依赖 | 否 |
| Android APK | minSdk 26、targetSdk 35；v2/v3 签名验证通过；两个 ABI 都导出 JNI 符号，LOAD 段 16 KiB 对齐 | 否（本机无设备和模拟器） |
| iOS XCFramework | 切片架构正确、导出 C ABI；同一 C ABI 在 macOS 上用 C 程序链接调用通过 | 否；本机没有 Xcode，Swift 外壳未编译 |

## 4. UI、视频与终端呈现

### 4.1 统一 UI 内核

最终产品使用一个统一的 UI 数据与渲染模型：

- `rf-ui-core`：页面、卡片、操作、焦点归属和导航，不依赖具体图形框架。
- `rf-ui`：统一窗口、输入、文本、DPI、视频/终端表面和 GPU 渲染。
- `rf-plugin`：向统一 UI 提供功能页面和命令，不创建互相割裂的产品界面。
- `rf-render`、`rf-terminal`：分别提供与 UI 框架无关的视频呈现和终端网格。

GPUI 仅可作为 `rf-ui` 的底层适配实现进行评估。若使用项目维护的 GPUI 下游分支，必须采用固定上游 commit、显式补丁、NOTICE、许可证和 rebase 测试，并完整支持统一 ViewModel、VideoPresenter 和 TerminalPresenter；不另建一套功能不同的 UI。裁剪不能破坏中文输入、Unicode、焦点、DPI、可访问性和测试能力。

### 4.2 视频呈现

`VideoPresenter` 同时支持：

- CPU BGRA/RGBA 兼容路径。
- YUV 纹理和 Shader 色彩转换。
- macOS CVPixelBuffer/IOSurface/Metal。
- Windows D3D11 共享纹理。
- Linux DMA-BUF/Vulkan/wgpu。
- 多窗口、多显示器和宫格视频合成。

### 4.3 终端呈现

`TerminalPresenter` 支持：

- Unicode、CJK 宽字符和字体 fallback。
- 颜色、样式、备用屏幕、光标和滚动区域。
- 有界滚动缓冲区、搜索、选择和复制。
- Bracketed paste、终端鼠标模式和窗口大小同步。
- URL、文件、图片和 OSC 52 等高风险扩展的显式本地授权。
- 与视频独立的刷新、背压和焦点管理。

## 5. 远程桌面与多显示器

### 5.1 媒体管线

```text
多显示器采集
  → 变化区域/光标/空闲检测
  → 按订阅缩放与色彩转换
  → 硬件或软件编码
  → 有界调度与路径感知码控
  → 网络
  → 重组与解码
  → 最新帧呈现
  → 接收反馈、关键帧请求和带宽估计
```

### 5.2 平台实现

| 平台 | 采集 | 输入注入与捕获 | 编解码与互操作 |
|---|---|---|---|
| Windows | DXGI Desktop Duplication、Windows.Graphics.Capture | SendInput、Raw Input、低级钩子 | Media Foundation、D3D11 Video Processor、共享纹理 |
| macOS | ScreenCaptureKit（当前实现为 CGDisplayStream：系统按目标尺寸缩放并交出 IOSurface，macOS 15 SDK 中标记为过时但运行时可用，之后迁移到 ScreenCaptureKit） | CGEventPost、CGEventTap | VideoToolbox、CVPixelBuffer、IOSurface、Metal |
| Linux Wayland | ScreenCast Portal、PipeWire | RemoteDesktop/InputCapture Portal、libei | VA-API、DMA-BUF、Vulkan/wgpu |
| Linux X11 | XShm、XDamage | XTest、XInput2 | VA-API 或软件路径 |
| Android | MediaProjection（每次会话由用户确认，需前台服务） | 注入：无障碍服务手势（`AccessibilityService.dispatchGesture`），不能注入物理键；捕获：应用内触摸、外接键盘与鼠标事件 | MediaCodec、AHardwareBuffer、Vulkan/GLES |
| Meta Quest（Horizon OS） | MediaProjection：整个视野或单个面板 | 注入：系统不提供；捕获：面板内手柄射线与捏合（标准触摸/指针事件）、蓝牙键盘与鼠标 | MediaCodec、Vulkan；沉浸模式经 OpenXR |
| iOS / iPadOS | ReplayKit 广播上传扩展（整屏共享，扩展进程内存受限） | 注入：系统不提供，只能被观看；捕获：UIKit 触摸、硬件键盘与指针事件 | VideoToolbox、CVPixelBuffer、IOSurface、Metal |

各平台能承担的角色由操作系统决定（`rf-platform::OsLimits`）：

| 平台 | 控制端 | 被控端 | 软件 KVM | SSH/终端客户端 | Relay/Rendezvous |
|---|---|---|---|---|---|
| macOS、Windows、Linux | 支持 | 支持（键盘与指针） | 源端与目标端 | 支持 | 支持 |
| Android | 支持 | 观看 + 触摸手势 | 只作目标端（指针转手势） | 支持 | 不支持 |
| Meta Quest（Horizon OS） | 支持（2D 面板与沉浸模式） | 只能被观看 | 不支持全局键鼠；远端屏幕作为虚拟显示器参与排列 | 支持 | 不支持 |
| iOS / iPadOS | 支持 | 只能被观看 | 不支持 | 支持 | 不支持 |

Android 和 iOS 的这些限制来自系统政策和公开资料，尚未在本项目中逐项验证。它们是操作系统约束，不是产品非目标。同一程序在移动平台上自动收窄被控端的能力上限，例如 iOS 被控端永远不能授予 `input`（`Os::agent_capability_ceiling`）。

平台适配必须处理以下情况：
- Windows UIPI 与安全桌面；
- macOS TCC 与 Secure Input；
- Wayland 合成器差异；
- Android 前台服务与 MediaProjection 授权失效；
- iOS 后台限制与广播扩展内存上限；
- 显示热插拔、锁屏、GPU 设备丢失和权限撤销。

### 5.3 编解码与质量

- 局域网与桌面内容优先使用图块编码：画面切成 64×64 图块，只发送与对方已收到内容不同的图块，LZ4 无损压缩；拥塞时被拒绝的包中的图块自动留到下一帧，因此只降低帧率、不产生错误画面；静止画面不产生数据。
- H.264 低延迟配置和软件回退构成通用兼容基线。当前实现：观看端在会话开始时告知可解码的格式（数据通道 `RFDCAP`），双方都支持 H.264 时被控端用 VideoToolbox 实时编码（无 B 帧、关键帧间隔 10 秒、按画面大小设定码率），以 Annex B 字节流发送；发送队列积压时暂停编码新画面而不丢弃已编码帧，发送失败或观看端解码出错（`RFDKEY`）时从关键帧重新开始。
- HEVC/AV1 通过能力和硬件支持协商。
- 支持长 GOP、按需 IDR、intra-refresh/LTR 和高质量静止细化帧。
- 文字清晰度和色彩范围作为显式媒体能力协商。
- HDR、4:4:4 和无损区域补丁按编解码能力独立协商。
- 专利和编解码器再分发由法律审查处理，不作默认合法假设。

### 5.4 多屏与宫格

- 每个远端显示器使用独立媒体流，不拼成超大图像。
- 本地多显示器可以一对一映射远端显示器。
- 宫格每个图块声明 `{max_width, max_height, max_fps, quality_tier}`。
- 非活动图块使用低帧率或快照，活动图块提高质量。
- 硬件解码会话达到上限时使用软件解码、降低帧率或快照模式。
- 同一时刻只有一个活动图块持有输入权，其他图块明确只读。

### 5.5 背压与承载

产品支持三种视频承载策略，并通过测量选择：

1. 每显示器可靠有序流，适合作为兼容性基线。
2. 每帧/GOP 独立流和截止时间 reset，配合 IDR、intra-refresh 或 LTR。
3. DATAGRAM/RTP 类承载，包含分包、FEC、NACK、抖动缓冲和选择性重传。

所有策略共享采集前跳帧、有界编码队列、解码后最新帧呈现和延迟导向码控。切换承载策略不修改设备认证或会话权限。

### 5.6 头显（Meta Quest / Horizon OS）

Horizon OS 基于 Android，Quest 与 Android 手机共用同一个安装包和同一个程序：

- **识别**：`rf-sys-android` 读取系统属性（厂商 Oculus/Meta、型号 Quest 3 等），`rf-platform::device_profile()` 报告 “Meta Horizon OS” 与头显外形；设备目录中显示为头显，名称使用型号（例如 “Meta Quest 3”）。
- **2D 面板模式**：应用作为普通 Android 应用运行在面板中（默认 1024×640dp，可调整大小），统一 UI 使用宽屏布局。手柄射线、手部捏合与鼠标以标准触摸/指针事件到达；B/Y 键为返回；输入框获得焦点时弹出系统键盘；蓝牙键盘与鼠标作用于有焦点的面板。控件整体放大 1.25 倍，接近 Meta 建议的 48dp 点击目标。
- **能力边界**：系统不允许应用捕获或注入全局键鼠，因此头显不能作为软件 KVM 的源端或目标端，也不监听被控连接；被控时只能被观看（MediaProjection 可共享整个视野或单个面板）。这些是系统约束，界面会说明原因，不显示无法使用的操作。
- **沉浸模式**：通过 OpenXR（Vulkan）把远程桌面的每个远端显示器渲染为空间中的独立虚拟屏幕，可以任意摆放和缩放，支持透视（passthrough）。虚拟屏幕与 §6.3 的统一桌面拓扑共用同一套排列模型：用户在头显中摆放的屏幕即是拓扑中的显示器，键盘与鼠标（蓝牙或经 KVM 转发）在虚拟屏幕之间越边移动。多个远端设备、多块显示器同时显示时遵循 §5.4 的宫格质量分级与解码会话上限。
- **打包**：`cargo xtask dist quest` 生成只含 arm64-v8a 的 `rustflows-<版本>-quest.apk`；清单声明 `com.oculus.supportedDevices` 与面板尺寸。用 `adb install` 或 Meta 的 `metavr app install` 在开发者模式的设备上安装。

## 6. 软件 KVM 与输入系统

### 6.1 输入语义

- 规范化物理键采用 USB HID Usage Page 0x07。
- 支持目标布局解释、Mac/Windows 修饰键预设和可选 Unicode 文本模式。
- 支持目标端 IME 和经过明确设计的控制端文本提交。
- 鼠标支持绝对坐标和相对原始增量模式。
- 远程视图窗口输入与全局 KVM 输入共用同一网络事件格式。

### 6.2 防卡键不变量

1. key-up 必须发送到接收对应 key-down 的设备。
2. 按键和按钮事件不合并、不静默丢弃。
3. 指针移动只在明确规则下合并。
4. 窗口失焦、设备切换、断线、路径迁移失败、租约丢失和会话结束时全部释放。
5. agent 维护已注入按键账本和看门狗。
6. 心跳携带输入序号和按住集合摘要。
7. 本地退出热键先于转发处理，永远不会发送到远端。
8. 路径迁移按序号去重，不能重复点击或绕过看门狗。

### 6.3 统一桌面拓扑

- 每台设备上报稳定 `display_id`、物理/逻辑矩形、DPI、旋转、刷新率和 `topology_epoch`。
- 用户把所有设备的显示器排布在统一逻辑桌面空间。
- 跨边映射按共享边段归一化比例进行。
- 支持角落死区、推边阈值、停留时间、修饰键越边和锁定当前设备。
- 拖拽中默认禁止越边。
- 显示器消失时按稳定 ID 和拓扑规则恢复，无法恢复则安全返回本地。
- 远程视图是本地表面，不与物理桌面边缘的 KVM 状态混淆。

## 7. SSH 与无图形控制

### 7.1 标准 SSH 直连

```text
rustflows 控制端终端视图 → VT 终端模拟器 → SSH 客户端 → 标准 sshd
```

- 目标无需安装 RustFlows agent，也无需图形环境。
- 支持系统 OpenSSH/PTY 和经过审查的 Rust SSH 实现。
- 使用参数数组启动外部进程，不拼接 shell 命令，不在命令行传密码或私钥内容。
- 支持密码、公钥和 keyboard-interactive 等标准认证方式。
- SSH agent forwarding、X11 forwarding 和通用端口转发默认关闭，并有独立策略。

### 7.2 RustFlows 路径上的 SSH

```text
SSH 客户端 → RustFlows 端到端安全路径 → Relay/P2P/受限 Agent 转发 → sshd
```

- SSH 保留自己的端到端主机密钥认证和加密。
- Agent 转发默认仅允许本机 loopback 上管理员批准的 SSH 端口。
- 目标地址和端口白名单防止 agent 成为通用内网跳板。
- RustFlows 设备身份、Relay 身份和 SSH 主机身份分别验证。
- 标准 `known_hosts` 或等效信任库处理未知和变化的主机密钥。
- 不使用 `StrictHostKeyChecking=no` 等绕过验证的配置。

### 7.3 其他无图形适配

- SFTP 与文件能力共享授权和审计。
- 串口控制台与 IPMI SOL 使用独立适配器和设备权限。
- 本地 PTY 与 SSH 分开授权，不因设备配对自动开放。
- Telnet 等明文协议默认不支持。
- 无图形 agent 使用 CLI 活动会话、系统日志和管理员配置的可见通知代替图形横幅。
- 无人值守策略必须由本地管理员显式配置，不能因无显示器而默认开放。

### 7.4 终端安全

- VT/ANSI/OSC 解析器进行长度限制、结构感知 fuzz 和资源限制。
- OSC 52 等远端修改本地剪贴板的能力默认关闭。
- URL、文件下载和本地命令调用需要用户确认。
- 多行高风险粘贴支持确认和 bracketed paste。
- 日志、审计和崩溃报告不记录终端正文、密码、私钥或 passphrase。

## 8. 帐号与 Git 控制面

### 8.1 身份模型

| 身份 | 用途 | 信任边界 |
|---|---|---|
| Account | 私人或组织设备集合 | 顶层策略命名空间 |
| Administrator | 注册设备、批准权限、签名策略 | 独立管理员密钥 |
| GitProviderIdentity | GitHub/Gitee 仓库访问 | 只证明仓库操作权限 |
| DeviceIdentity | 端到端连接认证 | 每台设备独立长期私钥 |
| SessionIdentity | 单次会话、路径和短期授权 | 可过期、撤销和重新认证 |
| SshHostIdentity | SSH 服务器认证 | 独立于 RustFlows 设备身份 |

### 8.2 Git 优先的私人帐号控制面

启用帐号时优先采用 GitHub/Gitee 私有仓库，同时支持本地和自托管 Git。仓库保存版本化期望状态：

```text
account                 帐号公开元数据与策略版本
devices/<device-id>     设备 ID、公钥、名称、组、能力和吊销状态
policies                管理员签名后的 ACL 和最低安全策略
routes                  路径、接口、Relay 区域和隐私规则
invitations             有过期时间的注册与连接邀请
audit                   配置变更历史和审批信息
```

- 不存设备私钥、Git PAT、OAuth token、SSH 私钥、密码或终端正文。
- 敏感配置使用标准算法按目标设备加密，私有仓库可见性不是加密边界。
- 私人帐号通过设备组和标签管理多台计算机，机器相关配置支持按设备覆盖。
- 组织可以通过分支和 Pull Request 完成注册、权限变更和双人审批。
- Git 提供商凭据保存在系统密钥库中，按设备使用最小权限、限定仓库的凭据，不共享帐号级 PAT。
- GitHub/Gitee 的 OAuth、细粒度权限和 API 差异由独立适配器处理。

### 8.2.1 个人模式（默认）

个人用户不需要任何配对或额外登录：

- 本机已经登录 GitHub/Gitee（`gh` 或 git 凭据管理器）时直接使用该登录；令牌每次现取，RustFlows 不保存。没有 git 的设备（手机、头显）通过浏览器授权或令牌登录。
- 首次使用时在账号中创建私有仓库 `rustflows-account`。每台设备只写自己的 `devices/<公钥指纹>.json`（名称、系统、局域网地址、服务端口），读取其他设备的文件；文件名与内容中的指纹不一致的记录被忽略。
- 连接时 rf-link 已验证对方持有该公钥的私钥，与设备目录比对即确认是本人的设备：本人设备之间直接连接和控制，不显示验证码，也不需要确认。是否允许本人设备直接控制本机由每台设备自己决定，默认允许，可随时关闭。
- 账号之外的设备只需输入 IP；首次连接时两边显示同一个 6 位验证码（TLS 导出密钥 + 承诺交换），被控端每次都需要本机同意，之后按公钥指纹记住该设备，身份变化时拒绝连接并要求重新验证。
- 本机退出 git 登录、关闭账号识别或在账号中移除设备后，不再信任对应设备。

### 8.3 注册、同步、撤销和抗回滚

1. 新设备本地生成密钥与注册请求。
2. 管理员审核设备指纹和权限后提交公开记录。
3. 设备同步时验证管理员签名、Account ID、策略版本、签发时间和有效期。
4. 吊销使用显式记录，不依赖“删除文件”推断全部安全语义。
5. 策略版本单调递增，本地记录最高已接受版本，旧快照不能恢复已撤销权限。
6. 离线缓存有有效期；高敏感操作在撤销状态未知或缓存过期时失败关闭。
7. 同步基于 base revision 处理冲突，不盲目 force push 覆盖其他设备记录。
8. Git 历史可被改写，commit 时间和哈希本身不构成防回滚机制。

### 8.4 Git 服务器机制的适用范围

适合：设备目录、ACL、审计历史、公钥、路由策略、离线邀请和实时服务地址发现。

不适合：高频心跳、实时 P2P 候选交换、打洞时序、SSH 字节流、视频、键鼠和大流量 Relay。

可选 Git 慢速邀请采用签名、目标加密、过期和一次性语义，只用于异步引导。实时连接不依赖 Git 提交延迟、API 限流或提供商在线状态。既有本地配对在 Git 服务不可用时仍按有效本地策略工作。

## 9. 网络、P2P 与调度路由

### 9.1 统一传输

- QUIC + TLS 1.3 提供多流、DATAGRAM、连接迁移和端到端安全。
- TLS/TCP 与 TLCP/TCP 提供相应密码 profile 的流传输实现。
- TCP 外层可以承载端到端 QUIC 报文，用于 UDP 被封锁的 Relay 路径。
- 所有传输实现同一组带类型、带优先级和有界流控的消息通道。
- 不把 QUIC 类型泄漏到 `rf-core`，保证国密和其他标准传输可接入。

### 9.2 实时 Rendezvous、STUN 与 Relay

- Rendezvous 处理实时邀请、候选地址、打洞时序、过期和 Relay 票据。
- STUN 用于发现 NAT 后候选地址，不负责设备认证。
- Relay 转发端到端密文，处理配额、限速、会话票据和区域策略。
- 信令包含 Account/Device/Session ID、nonce、候选、签发时间和过期时间，并经过认证与目标加密。
- Relay 与 Rendezvous 地址和策略可以通过 Git 控制面分发。

### 9.3 P2P 打洞

| 路径 | 来源 | 用途 |
|---|---|---|
| LAN/Host | 本机接口、手工地址或局域网发现 | 同网段和可路由私网 |
| STUN/Reflexive | STUN 和实时信令 | NAT 后 P2P 打洞 |
| Relay | 配置的 Relay | 打洞失败和 UDP 受限环境 |
| TCP 外层 | 受保护的 TCP/443 | UDP 封锁兼容 |

- 双方按协调时序执行连接检查，具有次数、速率、候选数量和超时限制。
- Relay 是完整产品的必备兜底路径。打洞失败必须使用 Relay；Relay 自身故障时明确报错并尝试其他允许路径，不能降低安全等级。
- 可以先使用 Relay 并后台探测 P2P，也可以按策略并行竞速。
- 候选地址用于连接检查，不证明身份；只有完成端到端握手和授权的路径才能激活。
- 候选检查不能被用作内网扫描、SSRF 或任意流量转发。

### 9.4 打洞后的安全通讯与路径迁移

- P2P 和 Relay 使用同一设备公钥、密码 profile、会话权限和抗重放保护。
- 路径变化不得关闭证书验证、接受新设备密钥、切换明文或降低密码 profile。
- 优先使用 QUIC 连接迁移；否则建立完整认证的新连接后移交应用会话。
- 迁移保持输入账本、事件序号、终端状态和授权租约。
- 新路径重新测量 RTT、MTU、丢包和拥塞状态，必要时重新 PMTUD 和码率收敛。
- 同会话迁移不重复弹授权；新设备身份、权限扩大或密钥变化必须重新授权。
- UI 显示 LAN/P2P/Relay/TCP 路径、切换原因和策略约束。

### 9.5 灵活调度

**设备调度**：按 Account、组、标签、能力、在线状态和用户明确选择确定目标，不因为设备空闲就自动执行未授权操作。

**路径调度**：每个会话独立选择路径，支持：

- `direct-only`、`relay-only` 和允许的路径集合。
- 指定网络接口、Relay 区域和计费网络规则。
- 禁止 Host 候选和地址隐私等级。
- RTT、抖动、丢包、带宽、路径成本、Relay 负载和能耗权重。
- KVM/SSH 的交互延迟与稳定性权重。
- 桌面的延迟、清晰度和带宽权重。
- 宫格的订阅配额与公平调度。
- 文件/音频的独立吞吐、实时性和成本权重。
- 滞回、最短驻留时间、失败冷却和振荡抑制。
- Standby/Relay 失败恢复和明确的安全断线。

多 Relay、区域路由和多路径聚合属于同一最终路由模型。任意多跳 Mesh 转发必须单独授权、限速和威胁建模，不能默认把设备变成通用网络节点。

## 10. 完整协议与通道

### 10.1 消息与版本

- 控制、输入、帐号、拓扑、终端元数据和传输元数据统一使用 Protobuf/prost。
- 视频、音频、终端字节和文件内容作为不透明载荷，具有独立长度和资源限制。
- ALPN 标识大版本，Hello 协商小版本、特性和密码 profile。
- 未知 critical 特性失败关闭，未知可选特性可以忽略。
- 所有消息在分配内存前检查长度、数量和嵌套限制。
- 常规构建不隐式下载或生成代码。

### 10.2 逻辑通道

| 通道 | 内容 | 调度规则 |
|---|---|---|
| C | Hello、能力、同意、拓扑、路径和关闭原因 | 可靠、严格限长、高优先级 |
| I | 输入事件、序号、心跳和按键摘要 | 最高交互优先级、有序、看门狗 |
| V | 多显示器视频 | 有界背压、路径感知码控 |
| T | SSH/PTY/终端字节和大小调整 | 独立低延迟、有界缓冲 |
| A | 远程音频 | 独立抖动缓冲和实时配额 |
| D | 光标、剪贴板和小数据 | 类型与大小白名单 |
| F | 文件与 SFTP | 低优先级、独立流控和配额 |
| R | Rendezvous、候选、路径测量与迁移 | 可靠、过期、nonce 和会话绑定 |

表中优先级仅指网络 QoS 和资源调度，不是产品功能优先级。

QUIC 优先级只影响本地缓冲数据的发送顺序，不能替代码率控制、队列管理和路径调度。心跳与输入保持有序关联，使输入被延迟时看门狗能够限制卡键风险。

## 11. 安全体系

### 11.1 配对与设备信任

- 每个安装实例生成长期设备身份密钥，私钥优先放入系统密钥库或合规密码模块。
- 支持完整公钥指纹固定、经过独立评审的 SAS/QR 配对和组织 CA。
- 首次配对不能采用静默 TOFU。
- 正常连接同时校验固定公钥和握手签名。
- 未知密钥、密钥变化、证书过期和吊销均失败关闭，没有“忽略并继续”。
- 配对不等于永久授权；会话仍按 Agent 策略和用户同意执行。
- 支持单个撤销、全部撤销、短时效证书和由旧密钥签名的轮换声明。

讨论目录中的 commit-reveal SAS 是候选设计，未经独立密码学评审和形式化验证前，不作为批准实现规格。

### 11.2 授权与可见性

能力至少包括：

```text
view / input / clipboard_in / clipboard_out
file_in / file_out / terminal / ssh_forward
serial / audio / route_admin / account_admin / device_admin
```

- 默认逐次同意和最小权限。
- 只读输入在 agent 端强制丢弃，不能只隐藏 UI。
- 图形会话持续显示状态和一键断开。
- Headless 会话通过 CLI、系统日志和可见通知提供状态。
- 无人值守由本地管理员显式配置。
- 所有管理操作、路径变化和权限变化记录审计元数据，不记录敏感正文。

### 11.3 国际密码、国密与算法敏捷

| Profile | 标准方向 | 传输 |
|---|---|---|
| INTL | TLS 1.3、标准 AEAD、标准密钥交换与签名 | QUIC 或 TCP |
| INTL-HYBRID | 经过标准化和评审的混合密钥交换 | 支持相应构造的 TLS/QUIC |
| CN-TLS13 | TLS 1.3 与 RFC 8998 等标准组合 | 经过验证的标准实现与传输 |
| CN-TLCP | TLCP、SM2/SM3/SM4 和适用商用密码模块 | TLCP/TCP 流 |
| CN-HYBRID | 仅采用已标准化、经过评审的组合 | 由对应标准决定 |

- 不修改 SM2、SM3、SM4 的算法、轮数、S 盒、密钥调度、Nonce 或标签规则。
- 实现优化限于常数时间、硬件加速、内存清理和输入验证，并通过官方向量与差分测试。
- TLCP 不是 QUIC 的直接替换；国密 QUIC 必须具有公认的报文保护和互通规范。
- 简单执行两次 `encrypt()` 不构成安全复合密码方案。
- 复合/分层方案必须具有独立密钥、完整认证、明确失效独立性和外部密码学评审。
- Profile 是带版本、不可变的命名组合，协商被 transcript 保护。
- 禁止跨传输自动降低 profile，支持允许、优先、强制策略和受控迁移。
- 支持流量密钥更新、长会话重握手、设备密钥轮换、撤销和过期。
- 默认禁用 0-RTT；任何启用场景必须有明确重放保护和重新授权检查。

### 11.4 Relay 与 P2P 攻击面

在正确端到端认证和 AEAD 下，Relay 不能读取明文或构造会被接受的新消息，但仍能：

- 丢弃、延迟、重排和尝试重放。
- 观察 IP、包长、时序、流量和会话元数据。
- 限速、拒绝服务和尝试错误撮合。
- 观察按键时序等侧信道。

协议必须使这些行为最终导致可观察延迟、明确身份错误或安全断线，而不是未授权输入。P2P 同样暴露网络地址信息，必须支持 Host 候选禁用、Relay-only 和地址隐私策略。

### 11.5 Git 与终端安全

- 仓库写权限不能替代管理员签名或设备认证。
- Git 邀请绑定 Account、目标、权限、nonce 和过期时间，使用后失效。
- 设备撤销同时处理仓库凭据和协议层设备信任。
- 终端输出与 Git 配置均视为不可信输入，进行解析限制和 fuzz。
- 所有外部进程使用参数数组，避免 shell 注入。
- 所有密钥库、日志、崩溃报告和诊断包进行敏感信息扫描。

## 12. 本地存储、同步与审计

每台设备维护：

- 设备私钥与系统密钥库引用。
- 本地配对信任库。
- Account 与管理员公钥。
- 最高已接受策略版本和吊销状态。
- 有有效期的 Git 配置缓存。
- SSH 主机密钥信任库。
- 本地显示器和 UI 覆盖配置。
- 路径测量、Relay 选择和调度状态。
- 有界审计元数据和诊断环缓冲区。

同步冲突必须显式处理。任何配置变更都需要验证 base revision、管理员签名、Account ID、版本和有效期。诊断包默认脱敏，终端、键鼠、剪贴板和文件正文不得进入日志。

## 13. 完整产品验收矩阵

以下所有领域共同构成最终产品 Definition of Done，不能按优先级删除：

| 领域 | 必须验证的结果 |
|---|---|
| 构建与依赖 | 五个平台全部预设的构建（`cargo xtask check`、`build`）、`cargo xtask invariants`、测试、cargo-deny、许可证、SBOM、依赖来源和可复现构建 |
| 配对与身份 | 完整指纹、SAS/QR、错误私钥、未知/变化密钥、撤销、轮换和 MITM 测试 |
| 帐号与 Git | 多设备同步、组/ACL、伪造提交、签名失败、冲突、吊销、快照回滚、限流和离线 |
| 远程桌面 | 多平台采集、编解码、软硬件路径、光标、锁屏、显示变化、窗口和全屏 |
| 多屏与宫格 | 多显示器独立流、热插拔、DPI、订阅、解码上限、活动图块和输入唯一性 |
| KVM | 越边、热键、退出、HID、修饰键、IME、卡键、断线和拖拽状态 |
| SSH/终端 | 标准 sshd、主机密钥、认证、CJK、备用屏幕、调整大小、高速输出和有界滚动 |
| SSH 转发 | Relay/P2P 路径、loopback 白名单、非授权目标拒绝和无明文泄漏 |
| 剪贴板/文件/音频 | 独立授权、类型限制、方向控制、背压、恶意内容和路径调度 |
| LAN/P2P/Relay | NAT 矩阵、STUN、打洞、失败回退、恶意候选、MTU 和 UDP 封锁 |
| 路径迁移 | 同身份、同权限、同 profile、输入去重、按键账本、终端状态和码率重收敛 |
| 调度路由 | direct/relay-only、接口、区域、隐私、成本、会话权重、滞回和振荡抑制 |
| 国际密码与国密 | 官方向量、至少两个独立实现互通、profile 策略、降级、吊销和重放测试 |
| 复合密码 | 独立评审、独立密钥、失效分析、版本化开关和回退禁止规则 |
| 协议与解析 | 单元、性质、确定性状态机、结构感知 fuzz、畸形输入和无界资源测试 |
| 网络损伤 | 延迟、抖动、丢包、重传、乱序、限速、MTU 黑洞、Relay 重启和网络切换 |
| 性能 | 陈旧度、输入延迟、首帧、重连、CPU/GPU、内存、句柄、带宽和长时间运行 |
| 安全发布 | 外部安全审计、配对/复合密码专项评审、威胁模型和敏感信息扫描 |

### 13.1 必须保持的安全验收

- 未配对、密钥变化、错误证书和无对应私钥的连接全部失败。
- 用户拒绝或超时后不能打开视频、终端或数据流。
- 只读会话中的输入在 agent 端被丢弃并计数。
- 按键过程中杀进程、断网或路径失败时，被控端在看门狗时限内全部释放。
- Relay 只能看到密文，Agent 白名单外主机和端口全部被拒绝。
- P2P、Relay 和 TCP 外层不存在明文、跳过证书或静默新密钥回退。
- 旧 Git 快照不能恢复已撤销权限，仓库写权限不能绕过管理员签名。
- 终端转义和协议 fuzz 不造成崩溃、越界、无界增长或未经确认的本地操作。
- 所有性能结果记录环境、版本、原始数据和复现命令。

## 14. 完整产品的工程分解

以下工作包描述并行工程边界，不表示功能优先级或交付先后：

| 工作包 | 负责内容 | 必须对接的公共接口 |
|---|---|---|
| 协议与核心 | rf-proto、rf-core、能力、版本、状态机 | Account、Session、Path、Capability |
| 帐号与 Git | rf-account、rf-git-control、撤销和策略 | DeviceIdentity、PolicyRevision |
| 网络与路由 | rf-net、rf-route、Rendezvous、Relay、STUN | Transport、PathMetrics、RoutePolicy |
| 图形媒体 | 采集、编解码、码控、订阅和音频 | FrameHandle、MediaSession |
| KVM 输入 | HID、拓扑、捕获、注入和看门狗 | InputEvent、InputLease |
| SSH 与终端 | OpenSSH/PTY、VT、SFTP 和 Headless 状态 | TerminalSession、ByteChannel |
| UI | GPUI 下游、自研原生 UI、桌面/终端呈现 | ViewModel、VideoPresenter、TerminalPresenter |
| 安全 | 配对、密钥库、INTL/CN profile、审计和威胁模型 | CryptoProvider、TrustStore、Policy |
| 测试与发布 | 全平台 CI、实验室、NAT 矩阵、fuzz、SBOM 和打包 | 所有公共接口 |

所有工作包从同一最终协议、帐号、能力和路径模型开始。公共接口变更必须更新完整验收矩阵，不能通过删除某个产品域来规避集成问题。

## 15. 依赖与许可证治理

- 固定 Rust 工具链、crate 版本和 Git commit，提交 lockfile。
- 使用 cargo-deny 检查许可证、来源、重复版本和 RustSec 公告。
- 使用 cargo-vet 或等效审计记录管理依赖变更。
- 发布生成 SBOM，支持离线和可复现构建。
- build.rs、proc-macro、FFI、原生二进制和网络下载行为单独审查。
- GPUI fork 保留上游、补丁、NOTICE 和 rebase 测试。
- RustDesk、Deskflow、Lan Mouse 只作为行为和公开资料参考，不直接合并代码。
- GPL/AGPL、H.264/HEVC、FFmpeg 配置和编解码器再分发逐项法律审查。
- GitHub/Gitee 适配遵循各自 API 权限、服务条款和限流要求。

## 16. 讨论与需求演进记录

本说明使用 Claude Code 独立会话进行过两轮架构讨论：

- 模型：`claude-opus-5-5`
- 推理强度：`xhigh`
- 会话 ID：`ad021a83-2c5b-44c8-ba12-4639b61f876d`
- 讨论输入：[`discussion/discussion-brief.md`](discussion/discussion-brief.md)
- 第一轮摘要与质疑：[`discussion/round-1-opus-summary.md`](discussion/round-1-opus-summary.md)
- 第二轮完整补充：[`discussion/round-2-opus-addendum.md`](discussion/round-2-opus-addendum.md)
- 最终产品需求整合：[`discussion/final-product-requirements.md`](discussion/final-product-requirements.md)

这些历史材料包含当时的缩减与阶段化建议。**用户随后明确要求所有需求不分优先级、直接按照最终产品设计、不能故意分阶段，因此 v0.4 已撤回其中的 MVP、功能非目标和延期路线。**

SSH/Headless、GitHub/Gitee 帐号控制面、P2P 和灵活路由是在上述两轮 Claude 讨论之后加入的扩展；最终无优先级设计同样是后续需求整合结果，未声称已由该 Claude 会话评审。

主要公开参考：

- [GPUI 官方说明](https://github.com/zed-industries/zed/tree/main/crates/gpui)
- [opencv-mobile](https://github.com/nihui/opencv-mobile)
- [RFC 9000：QUIC](https://www.rfc-editor.org/rfc/rfc9000)
- [RFC 9001：Using TLS to Secure QUIC](https://datatracker.ietf.org/doc/html/rfc9001)
- [RFC 8998：ShangMi Cipher Suites for TLS 1.3](https://www.rfc-editor.org/rfc/rfc8998)
- [RFC 8445：ICE](https://www.rfc-editor.org/rfc/rfc8445)
- [RFC 8489：STUN](https://www.rfc-editor.org/rfc/rfc8489)
- [Deskflow](https://github.com/deskflow/deskflow)
- [Lan Mouse](https://github.com/feschber/lan-mouse)
- [RustDesk](https://github.com/rustdesk/rustdesk)
