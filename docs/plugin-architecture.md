# RustFlows 插件架构与扩展边界

RustFlows 采用**编译期静态插件架构**（单一二进制 / 单一移动库，按 Cargo feature 组合装配功能模块），由核心宿主 [`crates/rf-plugin`](../crates/rf-plugin/src/lib.rs) 与 [`apps/rustflows`](../apps/rustflows/src/lib.rs) 统一管理。

## 1. 核心 vs 插件职责边界

| 层级 | 所在位置 | 职责 |
|---|---|---|
| 核心基础设施 | `rf-link`, `rf-proto`, `rf-session`, `rf-personal`, `rf-platform`, `rf-kvm`, `rf-ui`, `rf-plugin` | 身份密钥与指纹（Ed25519 / TLS 1.3 mTLS）、设备配对与授权、局域网/USB/P2P/中继/Git 通道连接、审计日志、通用 KVM 越边路由与拓扑引擎、统一 UI 渲染、插件宿主生命周期（`Host` / `AppBus`） |
| 静态功能插件 | `plugins/rf-plugin-*` | 声明 `Manifest`、向宿主注册页面/设置分组/CLI 子命令、实现各自业务状态机与交互逻辑，不直接依赖其他功能插件 |
| 单一程序装配层 | `apps/rustflows` | 按 Cargo `plugin-*` feature 构造 `Host`，注入共享 `Personal` 设备目录与 `AppBus`，不承接具体插件业务（如多机 KVM 会话与屏幕排布） |

### 内置插件清单

| 插件 ID | Cargo Feature | Crate | 页面 / 子命令 |
|---|---|---|---|
| `rustflows.kvm` | `plugin-kvm` | `rf-plugin-kvm` | 页面：`kvm`（设备）、`kvm-share`（键鼠共享）；命令：`kvm-id` |
| `rustflows.desktop` | `plugin-desktop` | `rf-plugin-desktop` | 页面：`desktop`（远程桌面） |
| `rustflows.terminal` | `plugin-terminal` | `rf-plugin-terminal` | 页面：`terminal`（终端） |
| `rustflows.transfer` | `plugin-transfer` | `rf-plugin-transfer` | 设置分组（剪贴板与文件） |
| `rustflows.diagnostics` | `plugin-diagnostics` | `rf-plugin-diagnostics` | 命令：`selftest` |
| `rustflows.rattle` | `plugin-rattle` | `rf-plugin-rattle` | 命令：`rattle` |
| `rustflows.system` | 宿主内置 | `apps/rustflows::system` | 系统设置、自动更新与悬浮球控制 |

## 2. 跨插件协作能力接口（`AppBus`）

插件之间严禁产生 Cargo 直接依赖（例如 `rf-plugin-kvm` 不依赖 `rf-plugin-desktop` 或 `rf-plugin-terminal`）。跨插件跳转与状态协同统一经由 `rf_plugin::AppBus` 完成：

- **能力发现**：`HostBuilder::build()` 校验所有插件清单、页面和命令不冲突后，自动将已装配的插件 ID 集合注入 `AppBus`（`set_installed_plugins`）。任意插件可通过 `bus.has_plugin(PLUGIN_DESKTOP)` / `bus.has_plugin(PLUGIN_TERMINAL)` 判断协作目标是否存在。
- **优雅降级**：当构建裁剪掉 `plugin-desktop` 或 `plugin-terminal` 时，`rf-plugin-kvm` 会自动隐藏对应跳转按钮并将快速直连主动作切换为 KVM；即使通过动作 ID 直接触发，也会给出明确提示而不进入失效状态。
- **活跃态互斥**：各插件通过 `bus.set_remote_busy(BUSY_*, active)` 汇报实时远程操控状态，供核心自动更新模块防打断保护。

## 3. 静态裁剪组合与回归验证

可通过以下命令在本地或 CI 中完整验证 12 组角色与插件组合（含无桌面插件的纯 KVM、无 agent 的单插件控制端、无图形服务端等）：

```bash
cargo xtask plugin-matrix
```

每组组合都会执行：
1. `cargo check -p rustflows --no-default-features --features <combo>`
2. `cargo test -p rustflows --lib --no-default-features --features <combo> host_`（覆盖 `Host` 装配、清单、`AppBus::has_plugin`、页面/子命令一致性、`tick` 与 `stop` 逆序生命周期回归）

## 4. 未来运行时插件扩展边界（当前未开放外部代码加载）

当前版本**严格禁止** `dlopen` / 动态库注入 / 未签名脚本在宿主进程内执行外部代码，以保证跨平台签名（macOS Notarization、Android/Quest/iOS 沙盒、Windows SmartScreen）与输入控制安全。

如需在后续演进中支持第三方运行时插件，应沿以下边界扩展，且复用现有 `Manifest`、声明式 `View` 与 `AppBus` 协议：

1. **进程外隔离或 WASM 沙盒**：第三方插件作为独立子进程（基于受控 IPC / JSON-RPC）或受限 WASI/WASM 模块运行，不共享宿主内存空间。
2. **签名清单与能力最小化授权**：插件必须携带由可信密钥签名的 `Manifest`，显式声明所需 `CapabilitySet` 与命令/页面范围，由核心层统一弹窗授权与持久化策略。
3. **宿主核心独占高危底座**：身份密钥、TLS 通道、配对信任、权限策略与操作审计始终留在核心进程内；运行时插件只能请求核心代发受控能力，无法直接读取密钥或绕过审计。
4. **生命周期与资源配额**：由 `Host` 统一监管插件启动、心跳、超时熔断与停止回收，确保单个第三方插件崩溃不影响主控与键鼠输入归还。
