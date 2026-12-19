//! 声明式多设备组合工作台（`fabric.toml` / `fabric.json`）。
//!
//! 零额外外部依赖：同时原生支持标准 JSON 与简洁直观的 `fabric.toml` 声明语法，
//! 让人类、AI 与 SI 用同一份配置把桌面电脑、手机、Meta Quest 3 与无操作系统裸机板卡
//! 组合成统一可复用的调试/测试/编程/浏览工作台。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// 裸机 / 硬件设备接入声明。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BareTargetSpec {
    /// 工作台内逻辑别名（例如 `"board"`、`"bios_kvm"`）。
    pub alias: String,
    /// 传输端点：`virtual://<name>`、`tcp://<host>:<port>` 或 `serial://<path>@<baud>`。
    pub transport: String,
    /// 可选 64 位预期公钥指纹（固定后防中间人）。
    #[serde(default)]
    pub expected_fp: Option<String>,
}

/// 隧道声明（正向 `-L` 或反向 `-R`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FabricTunnelSpec {
    /// 隧道名称（例如 `"cdp_win"`、`"dev_server_quest"`）。
    pub name: String,
    /// 目标角色或设备名。
    pub device: String,
    /// `"forward"`（把远端端口映射到本地）或 `"reverse"`（把本地端口暴露到远端）。
    #[serde(default = "default_forward")]
    pub mode: String,
    /// 本地端口（正向模式为监听端口，0=自动分配；反向模式为本机目标端口）。
    #[serde(default)]
    pub local_port: u16,
    /// 远端端口（正向模式为远端目标端口；反向模式为远端监听端口，0=自动分配）。
    #[serde(default)]
    pub remote_port: u16,
    /// 正向模式下远端目标主机（默认 `"127.0.0.1"`）。
    #[serde(default = "default_loopback")]
    pub remote_host: String,
}

fn default_forward() -> String {
    "forward".to_owned()
}

fn default_loopback() -> String {
    "127.0.0.1".to_owned()
}

/// 工作台可复用自动化步骤（供 AI / SI / 人类一键组合调试与测试）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FabricStepSpec {
    /// 步骤名。
    pub name: String,
    /// 目标设备、角色别名或组名（如 `"@desktops"`）。
    pub target: String,
    /// 动作类型：`"exec"` | `"bare_serial"` | `"bare_monitor"` | `"bare_gpio"` | `"cdp_probe"`。
    pub action: String,
    /// 主载荷（如命令字符串、串口输入或 `"pin=4,high=true"`）。
    #[serde(default)]
    pub arg: String,
    /// 可选期待子串（用于串口/命令断言）。
    #[serde(default)]
    pub expect: Option<String>,
    /// 超时毫秒（默认 15000）。
    #[serde(default = "default_step_timeout")]
    pub timeout_ms: u64,
}

fn default_step_timeout() -> u64 {
    15_000
}

/// 完整多设备工作台定义。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FabricSpec {
    /// 工作台名称。
    #[serde(default)]
    pub name: String,
    /// 描述。
    #[serde(default)]
    pub description: String,
    /// 角色别名 -> 实际设备名/指纹/地址。
    #[serde(default)]
    pub roles: BTreeMap<String, String>,
    /// 设备分组（如 `desktops = ["coder", "win_test"]`）。
    #[serde(default)]
    pub groups: BTreeMap<String, Vec<String>>,
    /// 需要自动挂载的无 OS 裸机设备列表。
    #[serde(default)]
    pub bare: Vec<BareTargetSpec>,
    /// 需要自动建立的加密端口转发与反向隧道列表。
    #[serde(default)]
    pub tunnels: Vec<FabricTunnelSpec>,
    /// 可选流水线步骤列表。
    #[serde(default)]
    pub steps: Vec<FabricStepSpec>,
}

impl FabricSpec {
    /// 从文件加载工作台定义（自动识别 JSON 或 `fabric.toml`）。
    pub fn load(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("无法读取工作台文件 {}：{e}", path.display()))?;
        Self::parse(&text)
    }

    /// 解析 JSON 或 `fabric.toml` 文本。
    pub fn parse(text: &str) -> Result<Self, String> {
        let trimmed = text.trim();
        if trimmed.starts_with('{') {
            return serde_json::from_str(trimmed)
                .map_err(|e| format!("JSON 工作台解析失败：{e}"));
        }
        parse_fabric_toml(trimmed)
    }

    /// 将角色别名或 `@group` 展开为实际设备名列表。
    pub fn resolve_targets(&self, target: &str) -> Vec<String> {
        let t = target.trim();
        if let Some(group_name) = t.strip_prefix('@')
            && let Some(members) = self.groups.get(group_name)
        {
            return members
                .iter()
                .map(|m| self.roles.get(m).cloned().unwrap_or_else(|| m.clone()))
                .collect();
        }
        if let Some(mapped) = self.roles.get(t) {
            return vec![mapped.clone()];
        }
        vec![t.to_owned()]
    }
}

fn strip_comment(line: &str) -> &str {
    let mut in_quote = false;
    let mut escaped = false;
    for (i, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quote {
            escaped = true;
            continue;
        }
        if ch == '"' {
            in_quote = !in_quote;
        } else if ch == '#' && !in_quote {
            return &line[..i];
        }
    }
    line
}

fn unquote(raw: &str) -> String {
    let s = raw.trim();
    if let Some(inner) = s.strip_prefix('"').and_then(|x| x.strip_suffix('"')) {
        return inner
            .replace("\\\"", "\"")
            .replace("\\n", "\n")
            .replace("\\r", "\r")
            .replace("\\\\", "\\");
    }
    if let Some(inner) = s.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
        return inner.to_owned();
    }
    s.to_owned()
}

fn parse_string_array(raw: &str) -> Vec<String> {
    let inner = raw
        .trim()
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(raw);
    inner
        .split(',')
        .map(unquote)
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_fabric_toml(text: &str) -> Result<FabricSpec, String> {
    #[derive(Clone, Copy)]
    enum Section {
        Root,
        Roles,
        Groups,
        Bare,
        Tunnel,
        Step,
    }
    let mut spec = FabricSpec::default();
    let mut section = Section::Root;

    for (line_no, raw_line) in text.lines().enumerate() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if let Some(arr) = line.strip_prefix("[[").and_then(|s| s.strip_suffix("]]")) {
            let name = arr.trim().rsplit('.').next().unwrap_or(arr.trim());
            match name {
                "bare" => {
                    spec.bare.push(BareTargetSpec {
                        alias: String::new(),
                        transport: String::new(),
                        expected_fp: None,
                    });
                    section = Section::Bare;
                }
                "tunnels" => {
                    spec.tunnels.push(FabricTunnelSpec {
                        name: String::new(),
                        device: String::new(),
                        mode: "forward".to_owned(),
                        local_port: 0,
                        remote_port: 0,
                        remote_host: "127.0.0.1".to_owned(),
                    });
                    section = Section::Tunnel;
                }
                "steps" => {
                    spec.steps.push(FabricStepSpec {
                        name: String::new(),
                        target: String::new(),
                        action: "exec".to_owned(),
                        arg: String::new(),
                        expect: None,
                        timeout_ms: default_step_timeout(),
                    });
                    section = Section::Step;
                }
                other => {
                    return Err(format!(
                        "fabric.toml 第 {} 行不支持的数组节 [[{other}]]",
                        line_no + 1
                    ));
                }
            }
            continue;
        }
        if let Some(tbl) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            let t = tbl.trim();
            if t == "roles" || t.ends_with(".roles") {
                section = Section::Roles;
            } else if t == "groups" || t.ends_with(".groups") {
                section = Section::Groups;
            } else if let Some(rest) = t.strip_prefix("fabric.") {
                if spec.name.is_empty() {
                    spec.name = rest.to_owned();
                }
                section = Section::Root;
            } else {
                section = Section::Root;
            }
            continue;
        }

        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("fabric.toml 第 {} 行语法无效：{line}", line_no + 1));
        };
        let key = k.trim();
        let val = v.trim();
        match section {
            Section::Root => match key {
                "name" => spec.name = unquote(val),
                "description" => spec.description = unquote(val),
                _ => {}
            },
            Section::Roles => {
                spec.roles.insert(key.to_owned(), unquote(val));
            }
            Section::Groups => {
                spec.groups.insert(key.to_owned(), parse_string_array(val));
            }
            Section::Bare => {
                if let Some(last) = spec.bare.last_mut() {
                    match key {
                        "alias" | "name" => last.alias = unquote(val),
                        "transport" | "uri" => last.transport = unquote(val),
                        "expected_fp" | "fingerprint" => {
                            let fp = unquote(val);
                            last.expected_fp = (!fp.is_empty()).then_some(fp);
                        }
                        _ => {}
                    }
                }
            }
            Section::Tunnel => {
                if let Some(last) = spec.tunnels.last_mut() {
                    match key {
                        "name" => last.name = unquote(val),
                        "device" | "role" => last.device = unquote(val),
                        "mode" => last.mode = unquote(val),
                        "local_port" => {
                            last.local_port = val
                                .parse::<u16>()
                                .map_err(|_| format!("第 {} 行无效端口号：{val}", line_no + 1))?;
                        }
                        "remote_port" => {
                            last.remote_port = val
                                .parse::<u16>()
                                .map_err(|_| format!("第 {} 行无效端口号：{val}", line_no + 1))?;
                        }
                        "remote_host" => last.remote_host = unquote(val),
                        _ => {}
                    }
                }
            }
            Section::Step => {
                if let Some(last) = spec.steps.last_mut() {
                    match key {
                        "name" => last.name = unquote(val),
                        "target" | "device" => last.target = unquote(val),
                        "action" => last.action = unquote(val),
                        "arg" | "command" => last.arg = unquote(val),
                        "expect" => {
                            let s = unquote(val);
                            last.expect = (!s.is_empty()).then_some(s);
                        }
                        "timeout_ms" => {
                            last.timeout_ms = val
                                .parse::<u64>()
                                .map_err(|_| format!("第 {} 行无效超时：{val}", line_no + 1))?;
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    if spec.name.is_empty() {
        spec.name = "default".to_owned();
    }
    Ok(spec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_declarative_fabric_toml_with_roles_groups_bare_and_tunnels() {
        let toml = r#"
[fabric.cross_lab]
description = "Mac + Win + Quest 3 + ESP32 联合调试"

[fabric.cross_lab.roles]
coder = "MacBook-Pro"
win = "MSI2024"
xr = "Meta Quest 3"

[fabric.cross_lab.groups]
desktops = ["coder", "win"]

[[bare]]
alias = "esp32-s3"
transport = "virtual://esp32-s3"

[[tunnels]]
name = "win_cdp"
device = "win"
mode = "forward"
local_port = 19222
remote_port = 9222

[[steps]]
name = "check-board"
target = "esp32-s3"
action = "bare_serial"
arg = "status\n"
expect = "OS=NONE"
"#;
        let spec = FabricSpec::parse(toml).ok();
        assert!(spec.is_some());
        let spec = spec.unwrap_or_default();
        assert_eq!(spec.name, "cross_lab");
        assert_eq!(
            spec.resolve_targets("@desktops"),
            vec!["MacBook-Pro".to_owned(), "MSI2024".to_owned()]
        );
        assert_eq!(spec.bare.len(), 1);
        assert_eq!(spec.bare[0].alias, "esp32-s3");
        assert_eq!(spec.tunnels.len(), 1);
        assert_eq!(spec.tunnels[0].remote_port, 9222);
        assert_eq!(spec.steps.len(), 1);
        assert_eq!(spec.steps[0].expect.as_deref(), Some("OS=NONE"));
    }
}
