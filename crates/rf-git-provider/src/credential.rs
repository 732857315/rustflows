//! 使用本机已有的 GitHub/Gitee 登录。
//!
//! 依次尝试：
//! 1. GitHub 命令行 `gh auth token`；
//! 2. git 凭据管理器 `git credential fill`（macOS 钥匙串、Windows 凭据管理器、libsecret 等）。
//!
//! 全部以非交互方式运行（不弹出输入框、不在终端提示），超时即放弃。没有找到时返回 None，
//! 由界面提供其他登录方式。移动平台没有这些工具，直接返回 None。

use crate::Provider;

/// 读取 `git credential fill` 的输出中的密码（令牌）字段。
pub fn parse_credential_output(output: &str) -> Option<String> {
    output
        .lines()
        .find_map(|l| l.strip_prefix("password="))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// 查找本机对该平台已有的登录令牌。
pub fn discover_token(provider: Provider) -> Option<String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = provider;
        None
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::discover(provider)
    }
}

/// 查找本机对指定 Git 主机（如自建 Gitea/GitLab）已有的凭据令牌。
pub fn discover_token_for_host(host: &str) -> Option<String> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = host;
        None
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        desktop::discover_host(host)
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod desktop {
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    use super::parse_credential_output;
    use crate::Provider;

    const TIMEOUT: Duration = Duration::from_secs(6);

    /// 图形界面启动的程序 PATH 往往很短，补上常见的安装位置。
    fn find(program: &str) -> Option<PathBuf> {
        let exe = if cfg!(windows) {
            format!("{program}.exe")
        } else {
            program.to_owned()
        };
        let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        if cfg!(windows) {
            for extra in [
                r"C:\Program Files\Git\cmd",
                r"C:\Program Files\Git\bin",
                r"C:\Program Files (x86)\Git\cmd",
                r"C:\Program Files\GitHub CLI",
                r"C:\Program Files (x86)\GitHub CLI",
            ] {
                dirs.push(PathBuf::from(extra));
            }
            if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                let base = PathBuf::from(local);
                dirs.push(base.join("Programs").join("Git").join("cmd"));
                dirs.push(base.join("GitHub CLI"));
            }
        } else {
            for extra in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
                dirs.push(PathBuf::from(extra));
            }
        }
        dirs.into_iter()
            .map(|d| d.join(&exe))
            .find(|p| p.is_file() && usable(p))
    }

    /// macOS 的 /usr/bin/git 在没有安装命令行工具时会弹出安装对话框，这种情况下不使用。
    fn usable(path: &Path) -> bool {
        if cfg!(target_os = "macos") && path == Path::new("/usr/bin/git") {
            return Path::new("/Library/Developer/CommandLineTools/usr/bin/git").exists()
                || Path::new("/Applications/Xcode.app").exists();
        }
        true
    }

    fn run(mut cmd: Command, input: &str) -> Option<String> {
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GCM_INTERACTIVE", "Never")
            .env("GH_PROMPT_DISABLED", "1");
        if cfg!(unix) {
            // 任何询问密码的程序都直接失败，不会弹出窗口。
            cmd.env("GIT_ASKPASS", "false").env("SSH_ASKPASS", "false");
        }
        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW：阻止 Windows 后台调用 git/gh 时闪烁黑框控制台窗口。
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn().ok()?;
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(input.as_bytes());
        }
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return None,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(30));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
        let mut out = String::new();
        child.stdout.take()?.read_to_string(&mut out).ok()?;
        Some(out)
    }

    pub(super) fn discover(provider: Provider) -> Option<String> {
        if provider == Provider::GitHub
            && let Some(gh) = find("gh")
        {
            let mut cmd = Command::new(gh);
            cmd.args(["auth", "token", "--hostname", "github.com"]);
            if let Some(token) = run(cmd, "")
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty() && !t.contains(char::is_whitespace))
            {
                return Some(token);
            }
        }
        if provider == Provider::GitLab
            && let Some(glab) = find("glab")
        {
            let mut cmd = Command::new(glab);
            cmd.args(["config", "get", "token", "--host", "gitlab.com"]);
            if let Some(token) = run(cmd, "")
                .map(|t| t.trim().to_owned())
                .filter(|t| !t.is_empty() && !t.contains(char::is_whitespace))
            {
                return Some(token);
            }
        }
        discover_host(provider.host())
    }

    pub(super) fn discover_host(host: &str) -> Option<String> {
        let host = host.trim();
        if host.is_empty() || host.contains('\n') || host.contains('\r') {
            return None;
        }
        let git = find("git")?;
        let mut cmd = Command::new(git);
        cmd.args(["credential", "fill"]);
        let input = format!("protocol=https\nhost={host}\n\n");
        run(cmd, &input).and_then(|out| parse_credential_output(&out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_git_credential_output() {
        let out = "protocol=https\nhost=github.com\nusername=alice\npassword=gho_abc123\n";
        assert_eq!(parse_credential_output(out).as_deref(), Some("gho_abc123"));
        assert_eq!(parse_credential_output("protocol=https\nhost=x\n"), None);
        assert_eq!(parse_credential_output("password=\n"), None);
    }
}
