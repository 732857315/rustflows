//! GUI 与 CLI 共用只读命令表。根据被控端系统选择语法，控制端平台不参与选择。

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ShellProfile {
    #[default]
    Unix,
    PowerShell,
    Android,
}

impl ShellProfile {
    pub fn for_os(os: &str) -> Option<Self> {
        match os.trim().to_ascii_lowercase().as_str() {
            "windows" | "win" | "win32" => Some(Self::PowerShell),
            "android" | "quest" | "meta horizon os" | "horizon os" | "android xr" | "pico os"
            | "vive xr" => Some(Self::Android),
            "linux" | "macos" | "mac" | "darwin" | "unix" => Some(Self::Unix),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Unix => "macOS / Linux",
            Self::PowerShell => "PowerShell",
            Self::Android => "Android / Quest",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Unix => Self::PowerShell,
            Self::PowerShell => Self::Android,
            Self::Android => Self::Unix,
        }
    }
}

#[derive(Debug)]
pub struct Preset {
    pub id: &'static str,
    pub label: &'static str,
    unix: &'static str,
    windows: &'static str,
    android: Option<&'static str>,
}

impl Preset {
    pub fn command(&self, profile: ShellProfile) -> Option<&'static str> {
        match profile {
            ShellProfile::Unix => Some(self.unix),
            ShellProfile::PowerShell => Some(self.windows),
            ShellProfile::Android => self.android,
        }
    }
}

pub const PRESETS: &[Preset] = &[
    Preset {
        id: "system",
        label: "系统信息",
        unix: "uname -a",
        windows: "[System.Environment]::OSVersion.VersionString",
        android: Some("getprop ro.build.version.release"),
    },
    Preset {
        id: "disk",
        label: "磁盘空间",
        unix: "df -h",
        windows: "Get-PSDrive -PSProvider FileSystem",
        android: Some("df -h /data"),
    },
    Preset {
        id: "uptime",
        label: "运行时间",
        unix: "uptime",
        windows: "(Get-Date) - (Get-CimInstance Win32_OperatingSystem).LastBootUpTime",
        android: Some("uptime"),
    },
    Preset {
        id: "docker",
        label: "容器",
        unix: "docker ps",
        windows: "docker ps",
        android: None,
    },
    Preset {
        id: "git",
        label: "Git 状态",
        unix: "git status",
        windows: "git status",
        android: None,
    },
    Preset {
        id: "pwd",
        label: "当前目录",
        unix: "pwd",
        windows: "Get-Location",
        android: Some("pwd"),
    },
    Preset {
        id: "user",
        label: "当前用户",
        unix: "whoami",
        windows: "whoami",
        android: Some("id"),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_follows_destination_and_unknown_platform_fails_closed() {
        let disk = PRESETS.iter().find(|p| p.id == "disk").unwrap();
        for (os, expected) in [
            ("Windows", "Get-PSDrive -PSProvider FileSystem"),
            ("macOS", "df -h"),
            ("linux", "df -h"),
            ("android", "df -h /data"),
            ("Quest", "df -h /data"),
            ("Meta Horizon OS", "df -h /data"),
        ] {
            assert_eq!(
                ShellProfile::for_os(os).and_then(|p| disk.command(p)),
                Some(expected)
            );
        }
        assert!(ShellProfile::for_os("unknown").is_none());
        for (i, preset) in PRESETS.iter().enumerate() {
            assert!(!PRESETS[..i].iter().any(|p| p.id == preset.id));
            for profile in [
                ShellProfile::Unix,
                ShellProfile::PowerShell,
                ShellProfile::Android,
            ] {
                if let Some(command) = preset.command(profile) {
                    assert!(!command.contains(['\n', '\r']) && !command.is_empty());
                }
            }
        }
    }
}
