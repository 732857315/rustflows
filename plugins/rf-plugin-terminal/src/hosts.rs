//! SSH 主机簿、最近连接、`~/.ssh/config` 自动发现与快捷命令片段。

use std::path::{Path, PathBuf};

/// 保存的常用 SSH 主机。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavedHost {
    pub(crate) name: String,
    pub(crate) target: String,
    pub(crate) group: String,
}

/// 从 `~/.ssh/config` 解析出的主机条目。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshConfigHost {
    /// `Host` 别名（直接传给系统 `ssh` 即可自动沿用 IdentityFile、ProxyJump 等配置）。
    pub(crate) alias: String,
    /// 用于展示的摘要（`user@hostname:port`）。
    pub(crate) detail: String,
}

/// 常用运维快捷命令片段（点击直接写入当前终端并回车）。
pub(crate) const SNIPPETS: &[(&str, &str)] = &[
    ("系统信息", "uname -a"),
    ("磁盘空间", "df -h"),
    ("负载", "uptime"),
    ("容器", "docker ps"),
    ("Git 状态", "git status"),
];

fn hosts_path(data_dir: &Path) -> PathBuf {
    data_dir.join("terminal").join("hosts.txt")
}

fn recent_path(data_dir: &Path) -> PathBuf {
    data_dir.join("terminal").join("recent.txt")
}

fn clean_field(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) fn load_saved_hosts(data_dir: &Path) -> Vec<SavedHost> {
    let Ok(text) = std::fs::read_to_string(hosts_path(data_dir)) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|line| {
            let mut it = line.split('\t');
            let name = it.next()?.trim();
            let target = it.next()?.trim();
            let group = it.next().unwrap_or("常用").trim();
            if name.is_empty() || target.is_empty() {
                return None;
            }
            Some(SavedHost {
                name: name.to_owned(),
                target: target.to_owned(),
                group: if group.is_empty() {
                    "常用".to_owned()
                } else {
                    group.to_owned()
                },
            })
        })
        .take(16)
        .collect()
}

pub(crate) fn save_saved_hosts(data_dir: &Path, hosts: &[SavedHost]) {
    let path = hosts_path(data_dir);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let body: Vec<String> = hosts
        .iter()
        .take(16)
        .map(|h| {
            format!(
                "{}\t{}\t{}",
                clean_field(&h.name),
                clean_field(&h.target),
                clean_field(&h.group)
            )
        })
        .collect();
    let _ = std::fs::write(path, body.join("\n"));
}

pub(crate) fn load_recent(data_dir: &Path) -> Vec<String> {
    std::fs::read_to_string(recent_path(data_dir))
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .take(8)
        .map(str::to_owned)
        .collect()
}

pub(crate) fn save_recent(data_dir: &Path, items: &[String]) {
    let path = recent_path(data_dir);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, items.join("\n"));
}

/// 读取用户本机 `~/.ssh/config`（若存在）中的具体主机别名。
/// Windows 优先使用 `USERPROFILE`，避免外部软件设置的 `HOME` 导致找不到 `~/.ssh/config`。
pub(crate) fn load_user_ssh_config() -> Vec<SshConfigHost> {
    #[cfg(target_os = "windows")]
    let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(target_os = "windows"))]
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    let Some(home) = home else {
        return Vec::new();
    };
    let path = PathBuf::from(home).join(".ssh").join("config");
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_ssh_config_str(&text)
}

/// 解析 `~/.ssh/config` 文本，跳过通配符 `*`/`?` 与否定项 `!`，最多返回 12 条。
pub(crate) fn parse_ssh_config_str(text: &str) -> Vec<SshConfigHost> {
    struct Current {
        aliases: Vec<String>,
        hostname: Option<String>,
        user: Option<String>,
        port: Option<String>,
    }
    let mut out: Vec<SshConfigHost> = Vec::new();
    let mut cur: Option<Current> = None;

    let flush = |cur: Option<Current>, out: &mut Vec<SshConfigHost>| {
        let Some(c) = cur else {
            return;
        };
        for alias in c.aliases {
            if out.iter().any(|e| e.alias == alias) || out.len() >= 12 {
                continue;
            }
            let host = c.hostname.as_deref().unwrap_or(&alias);
            let mut detail = match &c.user {
                Some(u) => format!("{u}@{host}"),
                None => host.to_owned(),
            };
            if let Some(p) = &c.port
                && p != "22"
            {
                detail.push(':');
                detail.push_str(p);
            }
            out.push(SshConfigHost { alias, detail });
        }
    };

    for raw_line in text.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let (key, val) = match line.split_once(|c: char| c.is_whitespace() || c == '=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), v.trim().trim_start_matches('=').trim()),
            None => continue,
        };
        if val.is_empty() {
            continue;
        }
        match key.as_str() {
            "host" => {
                flush(cur.take(), &mut out);
                let aliases: Vec<String> = val
                    .split_whitespace()
                    .filter(|a| {
                        !a.is_empty()
                            && !a.starts_with('!')
                            && !a.contains('*')
                            && !a.contains('?')
                            && !a.starts_with('-')
                    })
                    .map(str::to_owned)
                    .collect();
                if !aliases.is_empty() {
                    cur = Some(Current {
                        aliases,
                        hostname: None,
                        user: None,
                        port: None,
                    });
                }
            }
            "hostname" => {
                if let Some(c) = &mut cur {
                    c.hostname = Some(val.to_owned());
                }
            }
            "user" => {
                if let Some(c) = &mut cur {
                    c.user = Some(val.to_owned());
                }
            }
            "port" => {
                if let Some(c) = &mut cur {
                    c.port = Some(val.to_owned());
                }
            }
            _ => {}
        }
    }
    flush(cur, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config_skipping_wildcards() {
        let cfg = r#"
# 注释
Host *
    ServerAliveInterval 60

Host prod-api prod-backup
    HostName 10.0.1.20
    User deploy
    Port 2222

Host home-nas
    HostName 192.168.1.8
    User admin
    Port 22
"#;
        let hosts = parse_ssh_config_str(cfg);
        assert_eq!(hosts.len(), 3);
        assert_eq!(hosts[0].alias, "prod-api");
        assert_eq!(hosts[0].detail, "deploy@10.0.1.20:2222");
        assert_eq!(hosts[1].alias, "prod-backup");
        assert_eq!(hosts[2].alias, "home-nas");
        assert_eq!(hosts[2].detail, "admin@192.168.1.8");
    }

    #[test]
    fn saved_hosts_roundtrip() {
        let dir = std::env::temp_dir().join(format!("rf-term-hosts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let list = vec![SavedHost {
            name: "测试机".to_owned(),
            target: "root@192.168.1.9".to_owned(),
            group: "内网".to_owned(),
        }];
        save_saved_hosts(&dir, &list);
        assert_eq!(load_saved_hosts(&dir), list);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
