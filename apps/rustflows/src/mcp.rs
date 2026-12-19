//! `rustflows mcp`：内置标准 Model Context Protocol（MCP）JSON-RPC 2.0 服务端。
//!
//! 让 Antigravity、Claude Code、Cursor、Codex 以及任意 SI 自主编排集群无需任何外部胶水脚本，
//! 直接以结构化 Tool 操控并组合 macOS / Windows / Linux / Android / Meta Quest 3 与无操作系统裸机设备：
//! - 默认通过 **stdio**（stdin/stdout 逐行 JSON-RPC 2.0，所有日志严格输出至 stderr）接入 IDE/Agent；
//! - 支持 `--http 127.0.0.1:<port>` 模式供多客户端 SI 编排器并发调用；
//! - 支持最小权限范围约束（`--actor`、`--kind`、`--allow-devices`、`--allow-caps`、`--ttl`），
//!   自动复用运行中的 `rustflows daemon` 或按需在进程内启动 `FleetPool`。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rf_fabric::{ActorKind, FabricSpec, FleetPool};

use crate::daemon::{DaemonClient, dispatch_tool};
use crate::data_dir;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// MCP 会话安全上下文（租约范围与后端路由）。
pub(crate) struct McpRuntime {
    actor: String,
    kind: ActorKind,
    lease_id: Option<String>,
    backend: McpBackend,
}

enum McpBackend {
    Local(Arc<FleetPool>),
    Daemon(DaemonClient),
}

impl std::fmt::Debug for McpRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRuntime")
            .field("actor", &self.actor)
            .field("kind", &self.kind)
            .field("lease_id", &self.lease_id)
            .finish_non_exhaustive()
    }
}

impl McpRuntime {
    /// 创建嵌入式 `FleetPool` 运行时（供测试或无常驻 daemon 时独立运行）。
    pub(crate) fn embedded(
        pool: Arc<FleetPool>,
        actor: String,
        kind: ActorKind,
        allowed_devices: Vec<String>,
        allowed_ops: Vec<String>,
        ttl_secs: Option<u64>,
    ) -> Self {
        let lease_id = if kind == ActorKind::Human {
            None
        } else {
            let l = pool
                .leases()
                .issue(actor.clone(), kind, allowed_devices, allowed_ops, ttl_secs);
            Some(l.lease_id)
        };
        Self {
            actor,
            kind,
            lease_id,
            backend: McpBackend::Local(pool),
        }
    }

    /// 连接到运行中 `rustflows daemon` 并签发最小权限租约。
    pub(crate) fn via_daemon(
        client: DaemonClient,
        actor: String,
        kind: ActorKind,
        allowed_devices: Vec<String>,
        allowed_ops: Vec<String>,
        ttl_secs: Option<u64>,
    ) -> Self {
        let lease_id = if kind == ActorKind::Human {
            None
        } else {
            client
                .call(
                    "lease_control",
                    serde_json::json!({
                        "action": "issue",
                        "actor": actor,
                        "kind": match kind {
                            ActorKind::Human => "human",
                            ActorKind::Ai => "ai",
                            ActorKind::Si => "si",
                        },
                        "allowed_devices": allowed_devices,
                        "allowed_ops": allowed_ops,
                        "ttl_secs": ttl_secs,
                    }),
                )
                .ok()
                .and_then(|v| v.get("lease_id").and_then(|x| x.as_str()).map(str::to_owned))
        };
        Self {
            actor,
            kind,
            lease_id,
            backend: McpBackend::Daemon(client),
        }
    }

    /// 处理一条 MCP JSON-RPC 2.0 请求，返回 `Some(response)`（通知消息返回 `None`）。
    pub(crate) fn handle_message(&self, msg: &serde_json::Value) -> Option<serde_json::Value> {
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let id = msg.get("id").cloned();

        // 无 id 的 JSON-RPC notification 不回包。
        if id.is_none() || method.starts_with("notifications/") {
            return None;
        }
        let id = id.unwrap_or(serde_json::Value::Null);
        let params = msg
            .get("params")
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));

        match method {
            "initialize" => Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": {
                        "name": "rustflows-mcp",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            })),
            "ping" => Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })),
            "tools/list" => Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "tools": tool_definitions()
                }
            })),
            "tools/call" => {
                let tool_name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                let call_res = self.invoke_tool(tool_name, args);
                match call_res {
                    Ok(value) => {
                        let text = serde_json::to_string_pretty(&value)
                            .unwrap_or_else(|_| value.to_string());
                        Some(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "structuredContent": value,
                                "isError": false
                            }
                        }))
                    }
                    Err(err_msg) => Some(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": err_msg }],
                            "isError": true
                        }
                    })),
                }
            }
            other => Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("未知 MCP 方法：{other}")
                }
            })),
        }
    }

    fn invoke_tool(
        &self,
        tool_name: &str,
        mut args: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        match &self.backend {
            McpBackend::Local(pool) => dispatch_tool(
                pool,
                tool_name,
                &args,
                &self.actor,
                self.kind,
                self.lease_id.as_deref(),
            ),
            McpBackend::Daemon(client) => {
                if let Some(obj) = args.as_object_mut() {
                    obj.insert("_actor".to_owned(), serde_json::json!(self.actor));
                    obj.insert(
                        "_kind".to_owned(),
                        serde_json::json!(match self.kind {
                            ActorKind::Human => "human",
                            ActorKind::Ai => "ai",
                            ActorKind::Si => "si",
                        }),
                    );
                    if let Some(lid) = &self.lease_id {
                        obj.insert("_lease_id".to_owned(), serde_json::json!(lid));
                    }
                }
                client.call(tool_name, args)
            }
        }
    }
}

/// 全部面向调试、测试、编程、浏览、裸机硬件、Rattle 强兼容与多设备编排的 MCP Tool 定义。
pub(crate) fn tool_definitions() -> serde_json::Value {
    serde_json::json!([
        {
            "name": "fleet_list",
            "description": "列出当前设备池中的本机、OS 设备（macOS/Windows/Linux/Android/Quest 3）、无操作系统裸机设备（rf-bare）、活跃加密隧道与工作台角色。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "sync": { "type": "boolean", "description": "是否先同步账号设备目录" },
                    "probe": { "type": "boolean", "description": "是否实时探测局域网 TLS 在线状态" }
                }
            }
        },
        {
            "name": "fleet_info",
            "description": "查询单台设备（OS 设备、local 或无 OS 裸机）的版本、架构、显示器数、权限与能力位图。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "设备名、角色别名、local、裸机别名或 IP:端口" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "fleet_exec",
            "description": "在一台或多台设备（支持 @分组 与裸机固件监视器）上并发执行命令并返回结构化退出码、输出与耗时。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string", "description": "单个设备名、角色或 @分组" },
                    "devices": { "type": "array", "items": { "type": "string" }, "description": "并发目标设备列表" },
                    "command": { "type": "string", "description": "要执行的命令" },
                    "timeout_ms": { "type": "integer", "description": "超时毫秒数（默认 15000）" }
                },
                "required": ["command"]
            }
        },
        {
            "name": "screen_capture",
            "description": "抓取远端桌面或无 OS 裸机 OLED 帧缓冲，支持裁剪区域、保存 PNG、返回 Base64 以及 SHA-256 / 64 位感知哈希（dHash）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "display": { "type": "integer", "description": "显示器编号（默认 0）" },
                    "crop": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4, "description": "[x, y, width, height]" },
                    "save_path": { "type": "string", "description": "可选 PNG 保存路径" },
                    "include_base64": { "type": "boolean" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "screen_wait",
            "description": "等待目标设备画面发生变化（mode=change）或趋于稳定（mode=stable），用于确定性 UI/游戏/自动化测试，消除固定 sleep。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "mode": { "type": "string", "enum": ["change", "stable"] },
                    "display": { "type": "integer" },
                    "crop": { "type": "array", "items": { "type": "integer" }, "minItems": 4, "maxItems": 4 },
                    "diff_threshold": { "type": "number", "description": "变化像素比例阈值（默认 0.01）" },
                    "stable_ms": { "type": "integer", "description": "稳定持续毫秒（默认 600）" },
                    "timeout_ms": { "type": "integer", "description": "总超时毫秒（默认 15000）" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "input_sequence",
            "description": "在单次调用中执行多步原子键鼠自动化序列（move/click/drag/key/type/sleep），自动安全释放按键。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "steps": {
                        "type": "array",
                        "items": { "type": "object" },
                        "description": "动作序列，例如 [{\"op\":\"click\",\"x\":500,\"y\":300},{\"op\":\"type\",\"text\":\"hello\"},{\"op\":\"key\",\"combo\":\"enter\"}]"
                    }
                },
                "required": ["device", "steps"]
            }
        },
        {
            "name": "fs_list",
            "description": "列举远端或本机目录内容。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "path": { "type": "string" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "fs_upload",
            "description": "将本地单个文件或目录内文件通过加密通道推送到远端设备。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "local_path": { "type": "string" }
                },
                "required": ["device", "local_path"]
            }
        },
        {
            "name": "tunnel_open",
            "description": "建立端到端加密多路复用 TCP 隧道：mode=forward 把远端服务映射到本地（如 CDP/GDB/DB）；mode=reverse 把本地开发服暴露到远端设备（如 Quest 3/Win 无需 adb reverse）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "mode": { "type": "string", "enum": ["forward", "reverse"] },
                    "local_port": { "type": "integer", "description": "本地端口（forward 模式 0=自动分配；reverse 模式为本机目标服务端口）" },
                    "remote_port": { "type": "integer", "description": "远端端口（forward 模式为远端服务端口；reverse 模式 0=远端自动分配）" },
                    "remote_host": { "type": "string", "description": "默认 127.0.0.1" }
                },
                "required": ["device", "remote_port"]
            }
        },
        {
            "name": "tunnel_list",
            "description": "列举全部活跃的加密正向转发与反向隧道。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "tunnel_close",
            "description": "关闭指定编号的加密隧道。",
            "inputSchema": {
                "type": "object",
                "properties": { "tunnel_id": { "type": "string" } },
                "required": ["tunnel_id"]
            }
        },
        {
            "name": "browser_cdp",
            "description": "自动为远端 Chrome/Edge/WebView 建立加密 CDP 隧道并查询 /json/version 与 /json/list，返回可直接连接的本地 WebSocket 调试地址与页面列表。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "remote_port": { "type": "integer", "description": "远端浏览器调试端口（默认 9222）" },
                    "local_port": { "type": "integer", "description": "本地映射端口（默认 0 自动分配）" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "log_tail",
            "description": "按设备类型自动拉取最近诊断日志（Android/Quest logcat、macOS unified log、Windows EventLog、Linux journalctl 或裸机 UART 缓冲）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "lines": { "type": "integer" },
                    "filter": { "type": "string" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "bare_attach",
            "description": "挂载一台无操作系统裸机设备（rf-bare：virtual://<name>、tcp://<host>:<port> 或 serial://<path>@<baud>）并执行 X25519 双向指纹认证。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "alias": { "type": "string" },
                    "transport": { "type": "string" },
                    "expected_fp": { "type": "string", "description": "可选 64 位固定公钥指纹" }
                },
                "required": ["alias", "transport"]
            }
        },
        {
            "name": "bare_serial",
            "description": "向无 OS 裸机设备的 UART/控制台发送字节并读取输出，可选等待期待子串（expect）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "tx": { "type": "string" },
                    "expect": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                },
                "required": ["device"]
            }
        },
        {
            "name": "bare_gpio",
            "description": "读取或设置裸机设备 / 硬件电源继电器的 GPIO 引脚电平。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "pin": { "type": "integer" },
                    "high": { "type": "boolean", "description": "省略表示读取，传入 true/false 表示写入电平" }
                },
                "required": ["device", "pin"]
            }
        },
        {
            "name": "bare_hid",
            "description": "向裸机或纯硬件 CH9329 桥接器注入原始 USB-HID 键盘/鼠标报告（可控制 BIOS / UEFI / 无 OS 机器）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "kind": { "type": "string", "enum": ["keyboard", "mouse_abs", "mouse_rel", "release_all"] },
                    "modifiers": { "type": "integer" },
                    "keys": { "type": "array", "items": { "type": "integer" } },
                    "buttons": { "type": "integer" },
                    "x": { "type": "integer" },
                    "y": { "type": "integer" },
                    "dx": { "type": "integer" },
                    "dy": { "type": "integer" },
                    "wheel": { "type": "integer" }
                },
                "required": ["device", "kind"]
            }
        },
        {
            "name": "bare_mem",
            "description": "读取或写入裸机设备的内存 / MMIO 寄存器区间（支持十六进制地址与写载荷）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device": { "type": "string" },
                    "addr": { "type": ["integer", "string"] },
                    "len": { "type": "integer" },
                    "write_hex": { "type": "string" }
                },
                "required": ["device", "addr"]
            }
        },
        {
            "name": "fabric_apply",
            "description": "加载并物化声明式多设备工作台（fabric.toml 或 JSON），自动挂载裸机、打通隧道并可选执行多设备组合步骤。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "content": { "type": "string" },
                    "run_steps": { "type": "boolean" }
                }
            }
        },
        {
            "name": "lease_control",
            "description": "查询活跃 AI/SI 租约与操作审计日志，或执行人类一键全局暂停/恢复、单设备接管与租约吊销。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": { "type": "string", "enum": ["status", "pause_all", "resume_all", "pause_device", "resume_device", "issue", "revoke"] },
                    "device": { "type": "string" },
                    "lease_id": { "type": "string" },
                    "audit_limit": { "type": "integer" }
                }
            }
        },
        {
            "name": "rattle_info",
            "description": "探测本机 Rattle（rattle/bazel/antt）与跨后端 LLVM（rustc/kani/裸机与 WASM 目标）工具链能力。",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "rattle_transpile",
            "description": "将 Rattle（.rt/.rs）源码强兼容转译为全后端标准 Rust（Edition 2024），提取 AnTT 契约并可选降级为运行期断言或 Kani 证明义务。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "内联 .rt 源码文本（与 path 二选一）" },
                    "path": { "type": "string", "description": "本地 .rt/.rs 文件路径" },
                    "contracts": { "type": "string", "enum": ["check", "erase", "kani"] },
                    "no_std": { "type": "boolean" }
                }
            }
        },
        {
            "name": "rattle_run",
            "description": "跨后端编译并在本机直接执行 Rattle（.rt）源码或目录（自动启用 AnTT 契约防线并上报是否触发违约拦截）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "source": { "type": "string", "description": "内联 .rt 源码文本（与 path 二选一）" },
                    "path": { "type": "string", "description": "本地 .rt 文件或项目目录" },
                    "contracts": { "type": "string", "enum": ["check", "erase", "kani"] },
                    "args": { "type": "array", "items": { "type": "string" } },
                    "stdin": { "type": "string" },
                    "timeout_ms": { "type": "integer" }
                }
            }
        },
        {
            "name": "rattle_audit",
            "description": "审计 .rt/.rs 文件或 crate 目录的 Rattle 方言兼容度、契约覆盖率、ghost 项与 unsafe/FFI 证明阻断风险。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "source": { "type": "string" },
                    "name": { "type": "string" }
                }
            }
        },
        {
            "name": "rattle_export_bazel",
            "description": "将 Rust crate 或 .rt 源码反向导出为 anthropics/rattle 官方格式 Bazel 模块（MODULE.bazel + BUILD.bazel + specs/Lib.antt）。",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "output_dir": { "type": "string" },
                    "crate_name": { "type": "string" },
                    "rattle_path": { "type": "string" }
                },
                "required": ["path", "output_dir"]
            }
        }
    ])
}

/// 命令行入口：`rustflows mcp [...]`。
pub fn run_mcp(args: &[String]) -> ExitCode {
    let mut actor = "ai:mcp".to_owned();
    let mut kind = ActorKind::Ai;
    let mut allowed_devices: Vec<String> = vec!["*".to_owned()];
    let mut allowed_ops: Vec<String> = vec![
        "read".to_owned(),
        "exec".to_owned(),
        "input".to_owned(),
        "fs".to_owned(),
        "tunnel".to_owned(),
        "bare".to_owned(),
    ];
    let mut ttl_secs: Option<u64> = Some(3600);
    let mut http_addr: Option<SocketAddr> = None;
    let mut fabric_path: Option<PathBuf> = None;
    let mut no_daemon = false;

    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => {
                println!(
                    "用法：rustflows mcp [--actor 名称] [--kind ai|si|human]\n\
                                         [--allow-devices 设备1,设备2] [--allow-caps read,exec,input,fs,tunnel,bare]\n\
                                         [--ttl 秒数] [--fabric 工作台.toml] [--http 127.0.0.1:端口] [--no-daemon]\n\
                     启动内置 Model Context Protocol（MCP）服务端，供 AI 助手与 SI 编排系统直接控制和组合所有设备。"
                );
                return ExitCode::SUCCESS;
            }
            "--actor" => {
                if let Some(v) = it.next() {
                    actor = v.clone();
                }
            }
            "--kind" => {
                if let Some(v) = it.next() {
                    kind = ActorKind::parse(v);
                }
            }
            "--allow-devices" => {
                if let Some(v) = it.next() {
                    allowed_devices = v
                        .split(',')
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
            "--allow-caps" => {
                if let Some(v) = it.next() {
                    allowed_ops = v
                        .split(',')
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
            "--ttl" => {
                if let Some(v) = it.next() {
                    ttl_secs = v.parse::<u64>().ok().filter(|&n| n > 0);
                }
            }
            "--fabric" => {
                if let Some(v) = it.next() {
                    fabric_path = Some(PathBuf::from(v));
                }
            }
            "--http" => {
                let Some(raw) = it.next() else {
                    eprintln!("rustflows mcp: --http 需要监听地址（如 127.0.0.1:47991）");
                    return ExitCode::from(2);
                };
                match raw.parse::<SocketAddr>() {
                    Ok(addr) if addr.ip().is_loopback() => http_addr = Some(addr),
                    Ok(_) => {
                        eprintln!("rustflows mcp: 安全策略要求 --http 仅监听本机回环地址");
                        return ExitCode::from(2);
                    }
                    Err(_) => {
                        eprintln!("rustflows mcp: 无效 HTTP 地址：{raw}");
                        return ExitCode::from(2);
                    }
                }
            }
            "--no-daemon" => no_daemon = true,
            other => {
                eprintln!("rustflows mcp: 未知参数：{other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = data_dir();
    let runtime = if !no_daemon
        && let Some(client) = DaemonClient::try_connect(&dir)
    {
        eprintln!("[rustflows mcp] 已自动接入本地常驻 daemon 连接池");
        Arc::new(McpRuntime::via_daemon(
            client,
            actor,
            kind,
            allowed_devices,
            allowed_ops,
            ttl_secs,
        ))
    } else {
        let pool = match FleetPool::open(dir) {
            Ok(p) => Arc::new(p),
            Err(e) => {
                eprintln!("rustflows mcp: 初始化设备池失败：{e}");
                return ExitCode::FAILURE;
            }
        };
        Arc::new(McpRuntime::embedded(
            pool,
            actor,
            kind,
            allowed_devices,
            allowed_ops,
            ttl_secs,
        ))
    };

    if let Some(fp) = fabric_path {
        match FabricSpec::load(&fp)
            .and_then(|s| serde_json::to_value(s).map_err(|e| e.to_string()))
            .and_then(|v| {
                runtime.invoke_tool(
                    "fabric_apply",
                    serde_json::json!({ "spec": v, "run_steps": false }),
                )
            }) {
            Ok(_) => eprintln!("[rustflows mcp] 已预加载工作台：{}", fp.display()),
            Err(e) => eprintln!("[rustflows mcp] 预加载工作台失败：{e}"),
        }
    }

    if let Some(addr) = http_addr {
        return serve_mcp_http(runtime, addr);
    }
    serve_mcp_stdio(&runtime)
}

fn serve_mcp_stdio(runtime: &McpRuntime) -> ExitCode {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines() {
        let Ok(raw) = line else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = match serde_json::from_str::<serde_json::Value>(trimmed) {
            Ok(msg) => runtime.handle_message(&msg),
            Err(e) => Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": format!("JSON 解析失败：{e}") }
            })),
        };
        if let Some(reply) = resp
            && (writeln!(stdout, "{reply}").is_err() || stdout.flush().is_err())
        {
            break;
        }
    }
    ExitCode::SUCCESS
}

fn serve_mcp_http(runtime: Arc<McpRuntime>, addr: SocketAddr) -> ExitCode {
    let listener = match TcpListener::bind(addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("rustflows mcp: 无法绑定 {addr}：{e}");
            return ExitCode::FAILURE;
        }
    };
    let actual = listener.local_addr().unwrap_or(addr);
    eprintln!("[rustflows mcp] Streamable HTTP MCP 服务端已监听 http://{actual}/mcp");
    for incoming in listener.incoming().flatten() {
        let rt = runtime.clone();
        let _ = thread::Builder::new()
            .name("rf-mcp-http".to_owned())
            .spawn(move || handle_mcp_http(incoming, &rt));
    }
    ExitCode::SUCCESS
}

fn handle_mcp_http(mut stream: TcpStream, runtime: &McpRuntime) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(15)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));
    let Ok(r_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(r_clone);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = line.trim().split_once(':')
            && k.eq_ignore_ascii_case("content-length")
        {
            content_len = v.trim().parse::<usize>().unwrap_or(0).min(8 * 1024 * 1024);
        }
    }
    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        return;
    }
    let reply = match serde_json::from_slice::<serde_json::Value>(&body) {
        Ok(msg) => runtime.handle_message(&msg),
        Err(e) => Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": null,
            "error": { "code": -32700, "message": format!("JSON 解析失败：{e}") }
        })),
    };
    let payload = reply.map_or_else(|| "{}".to_owned(), |v| v.to_string());
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn mcp_protocol_initialize_list_and_call_bare_and_takeover() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rf-mcp-test-{}-{nanos}", std::process::id()));
        let pool = Arc::new(FleetPool::open(dir.clone()).unwrap());
        let rt = McpRuntime::embedded(
            pool,
            "ai:antigravity".to_owned(),
            ActorKind::Ai,
            vec!["*".to_owned()],
            vec!["read".to_owned(), "bare".to_owned(), "exec".to_owned()],
            Some(600),
        );

        let init = rt
            .handle_message(&serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}
            }))
            .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "rustflows-mcp");

        let list = rt
            .handle_message(&serde_json::json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/list"
            }))
            .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 24);

        let rt_transpile = rt
            .handle_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 21,
                "method": "tools/call",
                "params": {
                    "name": "rattle_transpile",
                    "arguments": {
                        "source": "#![total]\nfn inc(x: u32) -> u32\n requires { x < 100 }\n ensures { result ≡ x + 1 }\n{ x + 1 }",
                        "contracts": "check"
                    }
                }
            }))
            .unwrap();
        assert_eq!(rt_transpile["result"]["isError"], false);
        assert_eq!(
            rt_transpile["result"]["structuredContent"]["contracts"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        let attach = rt
            .handle_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "bare_attach",
                    "arguments": { "alias": "board1", "transport": "virtual://board1" }
                }
            }))
            .unwrap();
        assert_eq!(attach["result"]["isError"], false);
        assert_eq!(attach["result"]["structuredContent"]["name"], "board1");

        // 暂停全局 AI 后，bare_gpio 写入必须被阻止。
        let _ = rt.handle_message(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "lease_control",
                "arguments": { "action": "pause_all" }
            }
        }));
        let blocked = rt
            .handle_message(&serde_json::json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "bare_gpio",
                    "arguments": { "device": "board1", "pin": 2, "high": true }
                }
            }))
            .unwrap();
        assert_eq!(blocked["result"]["isError"], true);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
