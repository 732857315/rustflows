//! 面向人类 / AI / SI 三方协同的最小权限租约、人工一键接管门禁与操作审计环形日志。
//!
//! 安全原则：
//! - 人类操作（`ActorKind::Human`）始终拥有最高优先级，可随时暂停/恢复全局或单台设备的 AI/SI 自动化；
//! - AI / SI 租约必须受限：目标设备白名单 + 操作能力集合 + 过期时间（TTL）；
//! - 每次关键操作都以结构化元数据记入本地环形审计日志（不记录密码或剪贴板敏感明文）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_AUDIT_ENTRIES: usize = 500;

/// 控制主体类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ActorKind {
    /// 人类用户（GUI / CLI / VR / 手机），拥有最高接管权。
    Human,
    /// AI 编程/调试助手（MCP / IDE Agent）。
    Ai,
    /// SI / 自主编排集群与 CI 自动化流水线。
    Si,
}

impl ActorKind {
    /// 从字符串解析主体类别。
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "human" => ActorKind::Human,
            "si" | "ci" | "system" | "pipeline" => ActorKind::Si,
            _ => ActorKind::Ai,
        }
    }
}

/// 一份带有效期的最小权限能力租约。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActorLease {
    /// 租约唯一编号。
    pub lease_id: String,
    /// 主体显示名（例如 `ai:antigravity`、`si:nightly-qa`、`human:local`）。
    pub actor: String,
    /// 主体类别。
    pub kind: ActorKind,
    /// 允许访问的设备列表（支持 `"*"`、精确名或前缀通配如 `"esp32-*"`）。
    pub allowed_devices: Vec<String>,
    /// 允许执行的操作集合（`"*"` 或 `"read"` / `"exec"` / `"input"` / `"fs"` / `"tunnel"` / `"bare"` / `"power"` / `"admin"`）。
    pub allowed_ops: Vec<String>,
    /// Unix 秒级过期时间（`None` 表示不过期）。
    pub expires_at: Option<u64>,
    /// 租约是否已被人工暂停。
    pub paused: bool,
}

/// 单条结构化操作审计记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    /// Unix 毫秒时间戳。
    pub ts_ms: u64,
    /// 主体标识。
    pub actor: String,
    /// 主体类别。
    pub kind: ActorKind,
    /// 目标设备或工作台名。
    pub device: String,
    /// 操作名称（例如 `fleet_exec`、`bare_gpio`、`tunnel_open`）。
    pub op: String,
    /// 是否成功。
    pub ok: bool,
    /// 执行耗时（毫秒）。
    pub duration_ms: u64,
    /// 简短摘要（不含敏感正文）。
    pub detail: String,
}

/// 全局与单设备租约总控状态快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LeaseSnapshot {
    /// 全局 AI/SI 紧急暂停状态（开启后仅允许人类操作与只读查询）。
    pub global_paused: bool,
    /// 被人类单独接管暂停 AI/SI 的设备名列表。
    pub paused_devices: Vec<String>,
    /// 已登记的活跃租约列表。
    pub leases: Vec<ActorLease>,
    /// 最近的操作审计记录。
    pub recent_audit: Vec<AuditEntry>,
}

struct GuardState {
    global_paused: bool,
    paused_devices: HashSet<String>,
    leases: HashMap<String, ActorLease>,
    audit: VecDeque<AuditEntry>,
}

/// 线程安全的租约门禁与审计日志管理器。
pub struct LeaseGuard {
    next_id: AtomicU64,
    state: Mutex<GuardState>,
}

impl std::fmt::Debug for LeaseGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseGuard").finish_non_exhaustive()
    }
}

impl Default for LeaseGuard {
    fn default() -> Self {
        Self::new()
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

fn pattern_matches(pattern: &str, value: &str) -> bool {
    let p = pattern.trim();
    if p == "*" {
        return true;
    }
    if let Some(prefix) = p.strip_suffix('*') {
        return value
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase());
    }
    p.eq_ignore_ascii_case(value)
}

/// 将具体工具名归类为最小权限域，便于统一授予与审计。
pub fn op_category(op: &str) -> &'static str {
    match op {
        "fleet_list" | "fleet_info" | "screen_capture" | "screen_wait" | "fs_list"
        | "tunnel_list" | "log_tail" | "lease_control" | "devices" | "info" | "ls" => "read",
        "fleet_exec" | "exec" | "shell" => "exec",
        "input_sequence" | "click" | "move" | "key" | "type" => "input",
        "fs_transfer" | "fs_sync" | "get" | "put" | "mkdir" | "rm" | "mv" => "fs",
        "tunnel_open" | "tunnel_close" | "browser_cdp" | "tunnel" | "fabric_apply" => "tunnel",
        "bare_attach" | "bare_serial" | "bare_gpio" | "bare_hid" | "bare_mem" => "bare",
        "reboot" | "shutdown" | "bare_reset" => "power",
        _ => "admin",
    }
}

impl LeaseGuard {
    /// 创建默认租约门禁。
    pub fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            state: Mutex::new(GuardState {
                global_paused: false,
                paused_devices: HashSet::new(),
                leases: HashMap::new(),
                audit: VecDeque::with_capacity(MAX_AUDIT_ENTRIES),
            }),
        }
    }

    /// 签发一份新的最小权限租约。
    pub fn issue(
        &self,
        actor: impl Into<String>,
        kind: ActorKind,
        allowed_devices: Vec<String>,
        allowed_ops: Vec<String>,
        ttl_secs: Option<u64>,
    ) -> ActorLease {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let lease_id = format!("lease-{id:04}");
        let expires_at = ttl_secs.map(|t| now_secs().saturating_add(t));
        let lease = ActorLease {
            lease_id: lease_id.clone(),
            actor: actor.into(),
            kind,
            allowed_devices: if allowed_devices.is_empty() {
                vec!["*".to_owned()]
            } else {
                allowed_devices
            },
            allowed_ops: if allowed_ops.is_empty() {
                vec![
                    "read".to_owned(),
                    "exec".to_owned(),
                    "input".to_owned(),
                    "fs".to_owned(),
                    "tunnel".to_owned(),
                    "bare".to_owned(),
                ]
            } else {
                allowed_ops
            },
            expires_at,
            paused: false,
        };
        if let Ok(mut g) = self.state.lock() {
            g.leases.insert(lease_id, lease.clone());
        }
        lease
    }

    /// 人类紧急暂停或恢复全网 AI/SI 自动化控制。
    pub fn set_global_paused(&self, paused: bool) {
        if let Ok(mut g) = self.state.lock() {
            g.global_paused = paused;
        }
    }

    /// 人类单独接管（暂停或恢复）指定设备上的 AI/SI 控制权。
    pub fn set_device_paused(&self, device: &str, paused: bool) {
        if let Ok(mut g) = self.state.lock() {
            let key = device.trim().to_ascii_lowercase();
            if paused {
                g.paused_devices.insert(key);
            } else {
                g.paused_devices.remove(&key);
            }
        }
    }

    /// 暂停或恢复单份租约。
    pub fn set_lease_paused(&self, lease_id: &str, paused: bool) -> bool {
        if let Ok(mut g) = self.state.lock()
            && let Some(l) = g.leases.get_mut(lease_id)
        {
            l.paused = paused;
            return true;
        }
        false
    }

    /// 吊销单份租约。
    pub fn revoke(&self, lease_id: &str) -> bool {
        self.state
            .lock()
            .ok()
            .and_then(|mut g| g.leases.remove(lease_id))
            .is_some()
    }

    /// 校验控制主体是否有权对指定设备执行某项操作。
    pub fn authorize(
        &self,
        lease_id: Option<&str>,
        kind: ActorKind,
        device: &str,
        op: &str,
    ) -> Result<(), String> {
        // 人类永远拥有最高接管与直接操作权。
        if kind == ActorKind::Human {
            return Ok(());
        }
        let cat = op_category(op);
        let read_only = cat == "read";
        let g = self
            .state
            .lock()
            .map_err(|_| "租约状态锁失效".to_owned())?;
        if !read_only && g.global_paused {
            return Err("人类已开启全局暂停/接管，当前拒绝所有 AI/SI 变更操作".to_owned());
        }
        if !read_only && g.paused_devices.contains(&device.trim().to_ascii_lowercase()) {
            return Err(format!(
                "设备 {device} 当前已由人类接管暂停，拒绝 AI/SI 变更操作"
            ));
        }
        if let Some(id) = lease_id {
            let Some(lease) = g.leases.get(id) else {
                return Err(format!("租约 {id} 不存在或已被吊销"));
            };
            if lease.paused && !read_only {
                return Err(format!("租约 {id} 已被人工暂停"));
            }
            if let Some(exp) = lease.expires_at
                && now_secs() > exp
            {
                return Err(format!("租约 {id} 已超过 TTL 有效期"));
            }
            if !device.is_empty()
                && !lease
                    .allowed_devices
                    .iter()
                    .any(|pat| pattern_matches(pat, device))
            {
                return Err(format!("租约 {id} 未授权访问设备 {device}"));
            }
            if !lease
                .allowed_ops
                .iter()
                .any(|p| p == "*" || p.eq_ignore_ascii_case(op) || p.eq_ignore_ascii_case(cat))
            {
                return Err(format!(
                    "租约 {id} 未授权执行操作 {op}（权限域 {cat}）"
                ));
            }
        }
        Ok(())
    }

    /// 记录一条审计事件。
    #[allow(clippy::too_many_arguments)]
    pub fn record_audit(
        &self,
        actor: impl Into<String>,
        kind: ActorKind,
        device: impl Into<String>,
        op: impl Into<String>,
        ok: bool,
        duration_ms: u64,
        detail: impl Into<String>,
    ) {
        if let Ok(mut g) = self.state.lock() {
            if g.audit.len() >= MAX_AUDIT_ENTRIES {
                g.audit.pop_front();
            }
            g.audit.push_back(AuditEntry {
                ts_ms: now_millis(),
                actor: actor.into(),
                kind,
                device: device.into(),
                op: op.into(),
                ok,
                duration_ms,
                detail: detail.into(),
            });
        }
    }

    /// 导出完整租约与审计状态快照（最近 `audit_limit` 条）。
    pub fn snapshot(&self, audit_limit: usize) -> LeaseSnapshot {
        let Ok(g) = self.state.lock() else {
            return LeaseSnapshot {
                global_paused: false,
                paused_devices: Vec::new(),
                leases: Vec::new(),
                recent_audit: Vec::new(),
            };
        };
        let mut paused_devices: Vec<String> = g.paused_devices.iter().cloned().collect();
        paused_devices.sort();
        let mut leases: Vec<ActorLease> = g.leases.values().cloned().collect();
        leases.sort_by(|a, b| a.lease_id.cmp(&b.lease_id));
        let take = audit_limit.min(g.audit.len());
        let start = g.audit.len().saturating_sub(take);
        let recent_audit = g.audit.iter().skip(start).cloned().collect();
        LeaseSnapshot {
            global_paused: g.global_paused,
            paused_devices,
            leases,
            recent_audit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_lease_enforces_devices_ops_and_human_takeover() {
        let guard = LeaseGuard::new();
        let lease = guard.issue(
            "ai:debugger",
            ActorKind::Ai,
            vec!["MSI*".to_owned(), "esp32-s3".to_owned()],
            vec!["read".to_owned(), "exec".to_owned(), "bare".to_owned()],
            Some(300),
        );

        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MSI2024", "fleet_exec").is_ok());
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "esp32-s3", "bare_gpio").is_ok());
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MacBook", "fleet_exec").is_err());
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MSI2024", "shutdown").is_err());

        // 人类一键接管：阻断 AI 写入/执行，但只读查询与人类操作仍放行。
        guard.set_global_paused(true);
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MSI2024", "fleet_exec").is_err());
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MSI2024", "fleet_list").is_ok());
        assert!(guard.authorize(None, ActorKind::Human, "MSI2024", "shutdown").is_ok());

        guard.set_global_paused(false);
        assert!(guard.authorize(Some(&lease.lease_id), ActorKind::Ai, "MSI2024", "fleet_exec").is_ok());
    }
}
