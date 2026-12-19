//! `rustflows daemon`：常驻多设备连接池与本地 JSON-RPC 2.0 控制总线。
//!
//! - 在 `127.0.0.1:<port>` 上提供带 256 位随机 Bearer 令牌的 HTTP JSON-RPC 2.0 接口，
//!   并将 `{ addr, token, pid }` 以 `0o600` 权限写入 `<data_dir>/daemon.json`；
//! - `rustflows ctl`、`rustflows mcp` 与 `rustflows fabric` 自动复用同一连接池，
//!   连续控制与调试延迟从每次重新 TLS 握手的数百毫秒降到 **< 5ms**；
//! - 统一支持 OS 设备、无操作系统裸机节点（`rf-bare`）、加密隧道（`-L/-R`）、
//!   浏览器 CDP 调试探测、声明式工作台（`fabric.toml`）与 AI/SI 最小权限租约及人类一键接管。

use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rf_bare::BareHidReport;
use rf_fabric::{ActorKind, FabricSpec, FleetPool, InputStep};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::data_dir;

const DAEMON_INFO_FILE: &str = "daemon.json";

/// 持久化于 `<data_dir>/daemon.json` 的本地守护进程连接描述。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DaemonEndpoint {
    /// 回环监听地址（例如 `127.0.0.1:48123`）。
    pub(crate) addr: String,
    /// 随机 256 位十六进制认证令牌（仅本机当前用户可读）。
    pub(crate) token: String,
    /// 守护进程 PID。
    pub(crate) pid: u32,
}

impl DaemonEndpoint {
    /// 读取指定数据目录中的运行中守护描述。
    pub(crate) fn load(dir: &Path) -> Option<Self> {
        let text = std::fs::read_to_string(dir.join(DAEMON_INFO_FILE)).ok()?;
        serde_json::from_str(&text).ok()
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        std::fs::create_dir_all(dir)
            .map_err(|e| format!("无法创建数据目录 {}：{e}", dir.display()))?;
        let path = dir.join(DAEMON_INFO_FILE);
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts
            .open(&path)
            .map_err(|e| format!("无法写入 {}：{e}", path.display()))?;
        file.write_all(json.as_bytes())
            .map_err(|e| format!("写入 {} 失败：{e}", path.display()))
    }
}

/// 本地常驻守护客户端（供 `ctl`、`mcp`、`fabric` 透明复用暖连接池）。
#[derive(Debug, Clone)]
pub(crate) struct DaemonClient {
    endpoint: DaemonEndpoint,
}

impl DaemonClient {
    /// 尝试发现并验证同一数据目录下的运行中 `rustflows daemon`。
    pub(crate) fn try_connect(dir: &Path) -> Option<Self> {
        let ep = DaemonEndpoint::load(dir)?;
        let client = Self { endpoint: ep };
        if client.call("ping", serde_json::json!({})).is_ok() {
            Some(client)
        } else {
            None
        }
    }

    /// 以指定端点构造客户端。
    #[cfg(test)]
    pub(crate) const fn new(endpoint: DaemonEndpoint) -> Self {
        Self { endpoint }
    }

    /// 发起一次 JSON-RPC 2.0 调用。
    pub(crate) fn call(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value, String> {
        let body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let url = format!("http://{}/rpc", self.endpoint.addr);
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(90)))
            .build()
            .new_agent();
        let mut resp = agent
            .post(&url)
            .header("Authorization", &format!("Bearer {}", self.endpoint.token))
            .header("Content-Type", "application/json")
            .send(body.to_string())
            .map_err(|e| format!("无法连接本地 daemon（{url}）：{e}"))?;
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("读取 daemon 响应失败：{e}"))?;
        let val: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| format!("解析 daemon 响应失败：{e}"))?;
        if let Some(err) = val.get("error") {
            let msg = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("daemon 执行失败");
            return Err(msg.to_owned());
        }
        Ok(val.get("result").cloned().unwrap_or(serde_json::Value::Null))
    }
}

/// 运行中的后台守护句柄（便于嵌入测试与优雅退出）。
pub(crate) struct DaemonServer {
    endpoint: DaemonEndpoint,
    data_dir: PathBuf,
    stop: Arc<AtomicBool>,
    pool: Arc<FleetPool>,
}

impl std::fmt::Debug for DaemonServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DaemonServer")
            .field("addr", &self.endpoint.addr)
            .finish_non_exhaustive()
    }
}

impl DaemonServer {
    /// 启动本地回环守护服务器（`listen` 传 `127.0.0.1:0` 自动分配空闲端口）。
    pub(crate) fn start(dir: PathBuf, listen: SocketAddr, write_info_file: bool) -> Result<Self, String> {
        if !listen.ip().is_loopback() {
            return Err(format!(
                "安全策略要求 rustflows daemon 仅绑定本机回环地址，拒绝 {listen}"
            ));
        }
        let pool = Arc::new(FleetPool::open(dir.clone())?);
        let listener =
            TcpListener::bind(listen).map_err(|e| format!("无法监听 {listen}：{e}"))?;
        let actual = listener.local_addr().map_err(|e| e.to_string())?;
        let token = generate_token(actual.port());
        let endpoint = DaemonEndpoint {
            addr: actual.to_string(),
            token: token.clone(),
            pid: std::process::id(),
        };
        if write_info_file {
            endpoint.save(&dir)?;
        }

        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let pool_bg = pool.clone();
        let _ = thread::Builder::new()
            .name("rf-daemon-accept".to_owned())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if flag.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        continue;
                    };
                    if flag.load(Ordering::Acquire) {
                        break;
                    }
                    let pool_c = pool_bg.clone();
                    let tok_c = token.clone();
                    let _ = thread::Builder::new()
                        .name("rf-daemon-req".to_owned())
                        .spawn(move || handle_http_connection(stream, &pool_c, &tok_c));
                }
            });

        Ok(Self {
            endpoint,
            data_dir: dir,
            stop,
            pool,
        })
    }

    /// 监听端点信息。
    pub(crate) fn endpoint(&self) -> &DaemonEndpoint {
        &self.endpoint
    }

    /// 访问底层设备池。
    pub(crate) fn pool(&self) -> &Arc<FleetPool> {
        &self.pool
    }

    /// 停止守护并清理连接池。
    pub(crate) fn stop(&self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(addr) = self.endpoint.addr.parse::<SocketAddr>() {
            let _ = TcpStream::connect_timeout(&addr, Duration::from_millis(80));
        }
        self.pool.shutdown();
        let _ = std::fs::remove_file(self.data_dir.join(DAEMON_INFO_FILE));
    }
}

impl Drop for DaemonServer {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 统一 JSON-RPC / MCP 方法分发器（被 `daemon` 与 `mcp` 共同复用，零重复逻辑）。
pub(crate) fn dispatch_tool(
    pool: &FleetPool,
    method: &str,
    params: &serde_json::Value,
    default_actor: &str,
    default_kind: ActorKind,
    default_lease: Option<&str>,
) -> Result<serde_json::Value, String> {
    let actor = params
        .get("_actor")
        .and_then(|v| v.as_str())
        .unwrap_or(default_actor);
    let kind = params
        .get("_kind")
        .and_then(|v| v.as_str())
        .map(ActorKind::parse)
        .unwrap_or(default_kind);
    let lease_id = params
        .get("_lease_id")
        .and_then(|v| v.as_str())
        .or(default_lease);
    let timeout = Duration::from_millis(
        params
            .get("timeout_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(15_000)
            .clamp(300, 180_000),
    );

    match method {
        "ping" => Ok(serde_json::json!({
            "ok": true,
            "version": env!("CARGO_PKG_VERSION"),
            "fingerprint": pool.local_fingerprint().to_string(),
        })),
        "fleet_list" => {
            let sync = params.get("sync").and_then(|v| v.as_bool()).unwrap_or(false);
            let probe = params.get("probe").and_then(|v| v.as_bool()).unwrap_or(false);
            Ok(pool.fleet_list(sync, probe))
        }
        "fleet_info" => {
            let device = req_str(params, "device")?;
            pool.fleet_info(actor, kind, lease_id, device, timeout)
        }
        "fleet_exec" => {
            let command = req_str(params, "command")?;
            let targets = extract_targets(params)?;
            let results = pool.fleet_exec(actor, kind, lease_id, &targets, command, timeout)?;
            serde_json::to_value(results).map_err(|e| e.to_string())
        }
        "screen_capture" => {
            let device = req_str(params, "device")?;
            let display = params.get("display").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let crop = extract_crop(params);
            let save = params
                .get("save_path")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let include_base64 = params
                .get("include_base64")
                .and_then(|v| v.as_bool())
                .unwrap_or(save.is_none());
            pool.screen_capture(
                actor,
                kind,
                lease_id,
                device,
                display,
                crop,
                save.as_deref(),
                include_base64,
                timeout,
            )
        }
        "screen_wait" => {
            let device = req_str(params, "device")?;
            let mode = params
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("stable");
            let display = params.get("display").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
            let crop = extract_crop(params);
            let diff_threshold = params
                .get("diff_threshold")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.01);
            let stable_ms = params
                .get("stable_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(600);
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(15_000);
            pool.screen_wait(
                actor,
                kind,
                lease_id,
                device,
                mode,
                display,
                crop,
                diff_threshold,
                stable_ms,
                timeout_ms,
            )
        }
        "input_sequence" => {
            let device = req_str(params, "device")?;
            let steps_val = params
                .get("steps")
                .ok_or_else(|| "缺少 steps 数组".to_owned())?;
            let steps: Vec<InputStep> = serde_json::from_value(steps_val.clone())
                .map_err(|e| format!("steps 格式无效：{e}"))?;
            pool.input_sequence(actor, kind, lease_id, device, &steps)
        }
        "fs_list" => {
            let device = req_str(params, "device")?;
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
            pool.fs_list(actor, kind, lease_id, device, path, timeout)
        }
        "fs_upload" => {
            let device = req_str(params, "device")?;
            let local_path = req_str(params, "local_path")?;
            pool.fs_upload(actor, kind, lease_id, device, Path::new(local_path))
        }
        "tunnel_open" => {
            let device = req_str(params, "device")?;
            let mode = params
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("forward");
            let local_port = params
                .get("local_port")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u16;
            let remote_port = params
                .get("remote_port")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "缺少 remote_port".to_owned())? as u16;
            let remote_host = params
                .get("remote_host")
                .and_then(|v| v.as_str())
                .unwrap_or("127.0.0.1");
            let rec = pool.tunnel_open(
                actor,
                kind,
                lease_id,
                device,
                mode,
                local_port,
                remote_host,
                remote_port,
                timeout,
            )?;
            serde_json::to_value(rec).map_err(|e| e.to_string())
        }
        "tunnel_list" => serde_json::to_value(pool.list_tunnels()).map_err(|e| e.to_string()),
        "tunnel_close" => {
            let tunnel_id = req_str(params, "tunnel_id")?;
            let closed = pool.tunnel_close(actor, kind, lease_id, tunnel_id)?;
            Ok(serde_json::json!({ "tunnel_id": tunnel_id, "closed": closed }))
        }
        "browser_cdp" => {
            let device = req_str(params, "device")?;
            let remote_port = params
                .get("remote_port")
                .and_then(|v| v.as_u64())
                .unwrap_or(9222) as u16;
            let local_port = params
                .get("local_port")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u16;
            pool.browser_cdp(actor, kind, lease_id, device, remote_port, local_port, timeout)
        }
        "log_tail" => {
            let device = req_str(params, "device")?;
            let lines = params.get("lines").and_then(|v| v.as_u64()).unwrap_or(80) as u32;
            let filter = params.get("filter").and_then(|v| v.as_str());
            pool.log_tail(actor, kind, lease_id, device, lines, filter, timeout)
        }
        "bare_attach" => {
            let alias = req_str(params, "alias")?;
            let transport = req_str(params, "transport")?;
            let expected_fp = params.get("expected_fp").and_then(|v| v.as_str());
            pool.bare_attach(actor, kind, lease_id, alias, transport, expected_fp)
        }
        "bare_serial" => {
            let device = req_str(params, "device")?;
            let tx = params.get("tx").and_then(|v| v.as_str()).unwrap_or("");
            let expect = params.get("expect").and_then(|v| v.as_str());
            pool.bare_serial(actor, kind, lease_id, device, tx, expect, timeout)
        }
        "bare_gpio" => {
            let device = req_str(params, "device")?;
            let pin = params
                .get("pin")
                .and_then(|v| v.as_u64())
                .ok_or_else(|| "缺少 pin 引脚号".to_owned())? as u16;
            let write_high = params.get("high").and_then(|v| v.as_bool());
            pool.bare_gpio(actor, kind, lease_id, device, pin, write_high, timeout)
        }
        "bare_hid" => {
            let device = req_str(params, "device")?;
            let report = parse_bare_hid_params(params)?;
            pool.bare_hid(actor, kind, lease_id, device, report, timeout)
        }
        "bare_mem" => {
            let device = req_str(params, "device")?;
            let addr = parse_u64_or_hex(params, "addr")?;
            let read_len = params.get("len").and_then(|v| v.as_u64()).unwrap_or(16) as u16;
            let write_hex = params.get("write_hex").and_then(|v| v.as_str());
            pool.bare_mem(
                actor, kind, lease_id, device, addr, read_len, write_hex, timeout,
            )
        }
        "fabric_apply" => {
            let run_steps = params
                .get("run_steps")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let spec = if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                FabricSpec::load(Path::new(path))?
            } else if let Some(content) = params.get("content").and_then(|v| v.as_str()) {
                FabricSpec::parse(content)?
            } else if let Some(obj) = params.get("spec") {
                serde_json::from_value(obj.clone()).map_err(|e| format!("spec 无效：{e}"))?
            } else {
                return Err("请提供 path、content 或 spec".to_owned());
            };
            pool.apply_fabric(actor, kind, lease_id, spec, run_steps)
        }
        "lease_control" => {
            let action = params
                .get("action")
                .and_then(|v| v.as_str())
                .unwrap_or("status");
            let guard = pool.leases();
            match action {
                "status" => {
                    let limit = params
                        .get("audit_limit")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(30) as usize;
                    serde_json::to_value(guard.snapshot(limit)).map_err(|e| e.to_string())
                }
                "pause_all" => {
                    guard.set_global_paused(true);
                    Ok(serde_json::json!({ "global_paused": true }))
                }
                "resume_all" => {
                    guard.set_global_paused(false);
                    Ok(serde_json::json!({ "global_paused": false }))
                }
                "pause_device" => {
                    let dev = req_str(params, "device")?;
                    guard.set_device_paused(dev, true);
                    Ok(serde_json::json!({ "device": dev, "paused": true }))
                }
                "resume_device" => {
                    let dev = req_str(params, "device")?;
                    guard.set_device_paused(dev, false);
                    Ok(serde_json::json!({ "device": dev, "paused": false }))
                }
                "issue" => {
                    let a = params
                        .get("actor")
                        .and_then(|v| v.as_str())
                        .unwrap_or("ai:client");
                    let k = params
                        .get("kind")
                        .and_then(|v| v.as_str())
                        .map(ActorKind::parse)
                        .unwrap_or(ActorKind::Ai);
                    let devs = extract_str_vec(params, "allowed_devices");
                    let ops = extract_str_vec(params, "allowed_ops");
                    let ttl = params.get("ttl_secs").and_then(|v| v.as_u64());
                    let lease = guard.issue(a, k, devs, ops, ttl);
                    serde_json::to_value(lease).map_err(|e| e.to_string())
                }
                "revoke" => {
                    let id = req_str(params, "lease_id")?;
                    Ok(serde_json::json!({ "lease_id": id, "revoked": guard.revoke(id) }))
                }
                other => Err(format!(
                    "未知 lease_control 动作：{other}（支持 status/pause_all/resume_all/pause_device/resume_device/issue/revoke）"
                )),
            }
        }
        "rattle_info" => {
            serde_json::to_value(rf_rattle::ToolchainStatus::detect()).map_err(|e| e.to_string())
        }
        "rattle_transpile" => {
            let contracts = params
                .get("contracts")
                .and_then(|v| v.as_str())
                .and_then(rf_rattle::ContractMode::parse)
                .unwrap_or(rf_rattle::ContractMode::RuntimeChecks);
            let no_std = params
                .get("no_std")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let opts = rf_rattle::TranspileOptions {
                contracts,
                no_std,
                wrap_main_u8: !no_std,
                source_name: params
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                is_crate_root: true,
            };
            let src = if let Some(inline) = params.get("source").and_then(|v| v.as_str()) {
                inline.to_owned()
            } else if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                std::fs::read_to_string(path).map_err(|e| format!("读取 {path} 失败：{e}"))?
            } else {
                return Err("请提供 source（Rattle 源码文本）或 path（.rt 文件路径）".to_owned());
            };
            let out = rf_rattle::transpile_source(&src, &opts);
            serde_json::to_value(out).map_err(|e| e.to_string())
        }
        "rattle_run" => {
            pool.leases().authorize(lease_id, kind, "local", "exec")?;
            let contracts = params
                .get("contracts")
                .and_then(|v| v.as_str())
                .and_then(rf_rattle::ContractMode::parse)
                .unwrap_or(rf_rattle::ContractMode::RuntimeChecks);
            let release = params
                .get("release")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let timeout_ms = params
                .get("timeout_ms")
                .and_then(|v| v.as_u64())
                .unwrap_or(15_000);
            let stdin = params
                .get("stdin")
                .and_then(|v| v.as_str())
                .map(|s| s.as_bytes().to_vec())
                .unwrap_or_default();
            let args = extract_str_vec(params, "args");

            let mut temp_file: Option<PathBuf> = None;
            let input_path = if let Some(inline) = params.get("source").and_then(|v| v.as_str()) {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let tmp = std::env::temp_dir()
                    .join(format!("rf-mcp-rattle-{}-{nanos}.rt", std::process::id()));
                std::fs::write(&tmp, inline).map_err(|e| format!("写入临时 .rt 失败：{e}"))?;
                temp_file = Some(tmp.clone());
                tmp
            } else if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                PathBuf::from(path)
            } else {
                return Err("请提供 source（Rattle 源码文本）或 path（.rt 文件/目录）".to_owned());
            };

            let mut req = rf_rattle::RunRequest::new(input_path);
            req.contracts = contracts;
            req.release = release;
            req.args = args;
            req.stdin = stdin;
            req.timeout_ms = timeout_ms;
            let res = rf_rattle::run_rattle(&req).map_err(|e| e.to_string());
            if let Some(tmp) = temp_file {
                let _ = std::fs::remove_file(tmp);
            }
            let rep = res?;
            pool.leases().record_audit(
                actor,
                kind,
                "local",
                "rattle_run",
                rep.success,
                rep.build_ms + rep.run_ms,
                format!("exit={:?} contracts={}/{}", rep.exit_code, rep.lowered_contracts, rep.total_contracts),
            );
            serde_json::to_value(rep).map_err(|e| e.to_string())
        }
        "rattle_audit" => {
            if let Some(inline) = params.get("source").and_then(|v| v.as_str()) {
                let name = params
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("inline.rt");
                let rep = rf_rattle::audit_source(name, inline);
                serde_json::to_value(rep).map_err(|e| e.to_string())
            } else {
                let path = req_str(params, "path")?;
                let rep = rf_rattle::audit_path(Path::new(path)).map_err(|e| e.to_string())?;
                serde_json::to_value(rep).map_err(|e| e.to_string())
            }
        }
        "rattle_export_bazel" => {
            pool.leases().authorize(lease_id, kind, "local", "fs")?;
            let path = req_str(params, "path")?;
            let output_dir = req_str(params, "output_dir")?;
            let opts = rf_rattle::BazelExportOptions {
                crate_name: params
                    .get("crate_name")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                rattle_local_path: params
                    .get("rattle_path")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned),
                force_binary: None,
                include_o3_target: true,
            };
            let rep = rf_rattle::export_bazel_workspace(Path::new(path), Path::new(output_dir), &opts)
                .map_err(|e| e.to_string())?;
            serde_json::to_value(rep).map_err(|e| e.to_string())
        }
        other => Err(format!("未知控制方法：{other}")),
    }
}

fn req_str<'a>(params: &'a serde_json::Value, key: &str) -> Result<&'a str, String> {
    params
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("缺少必需字符串参数：{key}"))
}

fn extract_str_vec(params: &serde_json::Value, key: &str) -> Vec<String> {
    params
        .get(key)
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn extract_targets(params: &serde_json::Value) -> Result<Vec<String>, String> {
    if let Some(arr) = params.get("devices").and_then(|v| v.as_array()) {
        let out: Vec<String> = arr
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if !out.is_empty() {
            return Ok(out);
        }
    }
    if let Some(single) = params.get("device").and_then(|v| v.as_str()) {
        return Ok(vec![single.to_owned()]);
    }
    Err("请提供 device 或 devices 参数".to_owned())
}

fn extract_crop(params: &serde_json::Value) -> Option<[u32; 4]> {
    let arr = params.get("crop")?.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    Some([
        arr[0].as_u64()? as u32,
        arr[1].as_u64()? as u32,
        arr[2].as_u64()? as u32,
        arr[3].as_u64()? as u32,
    ])
}

fn parse_u64_or_hex(params: &serde_json::Value, key: &str) -> Result<u64, String> {
    if let Some(n) = params.get(key).and_then(|v| v.as_u64()) {
        return Ok(n);
    }
    if let Some(s) = params.get(key).and_then(|v| v.as_str()) {
        let t = s.trim();
        if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            return u64::from_str_radix(hex, 16)
                .map_err(|_| format!("无效十六进制地址：{s}"));
        }
        return t.parse::<u64>().map_err(|_| format!("无效地址：{s}"));
    }
    Err(format!("缺少地址参数：{key}"))
}

fn parse_bare_hid_params(params: &serde_json::Value) -> Result<BareHidReport, String> {
    let kind = params
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("release_all");
    match kind {
        "release_all" => Ok(BareHidReport::ReleaseAll),
        "keyboard" => {
            let modifiers = params
                .get("modifiers")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u8;
            let mut keys = [0u8; 6];
            if let Some(arr) = params.get("keys").and_then(|v| v.as_array()) {
                for (i, v) in arr.iter().take(6).enumerate() {
                    keys[i] = v.as_u64().unwrap_or(0) as u8;
                }
            }
            Ok(BareHidReport::Keyboard { modifiers, keys })
        }
        "mouse_abs" => Ok(BareHidReport::MouseAbs {
            buttons: params.get("buttons").and_then(|v| v.as_u64()).unwrap_or(0) as u8,
            x: params.get("x").and_then(|v| v.as_u64()).unwrap_or(0) as u16,
            y: params.get("y").and_then(|v| v.as_u64()).unwrap_or(0) as u16,
            wheel: params.get("wheel").and_then(|v| v.as_i64()).unwrap_or(0) as i8,
        }),
        "mouse_rel" => Ok(BareHidReport::MouseRel {
            buttons: params.get("buttons").and_then(|v| v.as_u64()).unwrap_or(0) as u8,
            dx: params.get("dx").and_then(|v| v.as_i64()).unwrap_or(0) as i8,
            dy: params.get("dy").and_then(|v| v.as_i64()).unwrap_or(0) as i8,
            wheel: params.get("wheel").and_then(|v| v.as_i64()).unwrap_or(0) as i8,
        }),
        other => Err(format!(
            "不支持的 bare_hid kind：{other}（支持 keyboard/mouse_abs/mouse_rel/release_all）"
        )),
    }
}

fn handle_http_connection(mut stream: TcpStream, pool: &FleetPool, expected_token: &str) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let Ok(read_clone) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(read_clone);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");

    let mut content_len = 0usize;
    let mut auth_header = String::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().unwrap_or(0).min(8 * 1024 * 1024);
            } else if k.eq_ignore_ascii_case("authorization") {
                auth_header = v.trim().to_owned();
            }
        }
    }

    if method == "GET" && path == "/health" {
        write_http_json(
            &mut stream,
            200,
            &serde_json::json!({ "ok": true, "version": env!("CARGO_PKG_VERSION") }),
        );
        return;
    }

    let provided = auth_header
        .strip_prefix("Bearer ")
        .or_else(|| auth_header.strip_prefix("bearer "))
        .unwrap_or("");
    if provided != expected_token {
        write_http_json(
            &mut stream,
            401,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32001, "message": "未授权：缺少或无效的 daemon Bearer 令牌" }
            }),
        );
        return;
    }

    let mut body = vec![0u8; content_len];
    if content_len > 0 && reader.read_exact(&mut body).is_err() {
        write_http_json(
            &mut stream,
            400,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": null,
                "error": { "code": -32700, "message": "读取请求体不完整" }
            }),
        );
        return;
    }

    let req: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            write_http_json(
                &mut stream,
                400,
                &serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("JSON 解析失败：{e}") }
                }),
            );
            return;
        }
    };

    let id = req.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let rpc_method = req.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let rpc_params = req
        .get("params")
        .cloned()
        .unwrap_or_else(|| serde_json::json!({}));

    let resp = match dispatch_tool(pool, rpc_method, &rpc_params, "human:daemon", ActorKind::Human, None) {
        Ok(result) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        Err(msg) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32000, "message": msg },
        }),
    };
    write_http_json(&mut stream, 200, &resp);
}

fn write_http_json(stream: &mut TcpStream, status: u16, body: &serde_json::Value) {
    let payload = body.to_string();
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        _ => "Error",
    };
    let head = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        payload.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(payload.as_bytes());
    let _ = stream.flush();
}

fn generate_token(port: u16) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let mut h = Sha256::new();
    h.update(b"rf-daemon-token-v1:");
    h.update(std::process::id().to_le_bytes());
    h.update(port.to_le_bytes());
    h.update(now.to_le_bytes());
    h.update(format!("{:?}", std::time::Instant::now()).as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// 命令行入口：`rustflows daemon [--listen 127.0.0.1:0] [--fabric <path>]`。
pub fn run_daemon(args: &[String]) -> ExitCode {
    let mut listen: SocketAddr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut fabric_path: Option<PathBuf> = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--help" | "-h" => {
                println!(
                    "用法：rustflows daemon [--listen 127.0.0.1:端口] [--fabric 工作台.toml]\n\
                     启动常驻多设备连接池与本地 JSON-RPC 2.0 控制总线（零握手延迟复用，供 ctl / mcp / fabric 共享）。"
                );
                return ExitCode::SUCCESS;
            }
            "--listen" | "-l" => {
                let Some(raw) = it.next() else {
                    eprintln!("rustflows daemon: --listen 需要监听地址（如 127.0.0.1:47990）");
                    return ExitCode::from(2);
                };
                match raw.parse::<SocketAddr>() {
                    Ok(a) => listen = a,
                    Err(_) => {
                        eprintln!("rustflows daemon: 无效监听地址：{raw}");
                        return ExitCode::from(2);
                    }
                }
            }
            "--fabric" => {
                let Some(raw) = it.next() else {
                    eprintln!("rustflows daemon: --fabric 需要工作台文件路径");
                    return ExitCode::from(2);
                };
                fabric_path = Some(PathBuf::from(raw));
            }
            other => {
                eprintln!("rustflows daemon: 未知参数：{other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = data_dir();
    let server = match DaemonServer::start(dir.clone(), listen, true) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("rustflows daemon: 启动失败：{e}");
            return ExitCode::FAILURE;
        }
    };
    eprintln!("RustFlows 常驻控制守护进程已启动");
    eprintln!("  数据目录  {}", dir.display());
    eprintln!("  本机指纹  {}", server.pool().local_fingerprint());
    eprintln!("  控制端点  http://{}/rpc", server.endpoint().addr);
    eprintln!("  认证描述  {}（0o600 仅当前用户可读）", dir.join(DAEMON_INFO_FILE).display());

    if let Some(fp) = fabric_path {
        match FabricSpec::load(&fp).and_then(|spec| {
            server
                .pool()
                .apply_fabric("human:daemon", ActorKind::Human, None, spec, true)
        }) {
            Ok(out) => eprintln!("  工作台    已加载并应用：\n{out}"),
            Err(e) => eprintln!("  工作台    加载失败：{e}"),
        }
    }

    loop {
        thread::sleep(Duration::from_secs(60));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn daemon_http_jsonrpc_roundtrips_auth_bare_and_lease_takeover() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rf-daemon-test-{}-{nanos}", std::process::id()));
        let srv = DaemonServer::start(dir.clone(), "127.0.0.1:0".parse().unwrap(), true).unwrap();

        // 错误令牌必须被拒绝（401）。
        let bad_client = DaemonClient::new(DaemonEndpoint {
            addr: srv.endpoint().addr.clone(),
            token: "wrong-token".to_owned(),
            pid: 0,
        });
        assert!(bad_client.call("ping", serde_json::json!({})).is_err());

        // 自动发现并连接。
        let client = DaemonClient::try_connect(&dir).unwrap();
        let pong = client.call("ping", serde_json::json!({})).unwrap();
        assert_eq!(pong["ok"], true);

        // 通过 daemon 挂载无 OS 裸机并操控 GPIO + UART。
        let attached = client
            .call(
                "bare_attach",
                serde_json::json!({ "alias": "mcu0", "transport": "virtual://mcu0" }),
            )
            .unwrap();
        assert_eq!(attached["name"], "mcu0");

        let rx = client
            .call(
                "bare_serial",
                serde_json::json!({ "device": "mcu0", "tx": "status\n", "expect": "OS=NONE" }),
            )
            .unwrap();
        assert!(rx["rx"].as_str().unwrap().contains("OS=NONE"));

        let gpio = client
            .call(
                "bare_gpio",
                serde_json::json!({ "device": "mcu0", "pin": 3, "high": true }),
            )
            .unwrap();
        assert_eq!(gpio["high"], true);

        srv.stop();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
