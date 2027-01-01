//! 单次命令默认流式输出，脚本可选择有界 JSON 摘要。与交互终端共用跨平台命令表。
use super::*;
use rf_session::shell_presets::{PRESETS, Preset, ShellProfile};

const MAX_OUTPUT: usize = 4 * 1024 * 1024;

pub(super) fn parse_options(args: &[String], default_ms: u64) -> Result<(u64, &[String]), String> {
    let mut ms = default_ms;
    let mut rest = args;
    while let Some((flag, tail)) = rest.split_first() {
        match flag.as_str() {
            "--timeout" => {
                let raw = require_arg(tail, 0, "--timeout <毫秒>")?;
                ms = raw.parse().map_err(|_| format!("无效毫秒数：{raw}"))?;
                rest = &tail[1..];
            }
            _ => break,
        }
    }
    Ok((ms, rest))
}

pub(super) fn script(parts: &[String]) -> Result<String, String> {
    let command = match parts.split_first() {
        Some((flag, rest)) if flag == "--" => rest,
        _ => parts,
    }
    .join(" ");
    if command.trim().is_empty() {
        return Err("请提供要执行的命令".to_owned());
    }
    if command.len() > rf_session::MAX_EXEC_BYTES {
        return Err(format!(
            "命令过长，最多 {} 字节",
            rf_session::MAX_EXEC_BYTES
        ));
    }
    Ok(command)
}

#[derive(Debug)]
enum Request {
    Script(String),
    Preset(&'static Preset),
}

impl Request {
    fn parse(args: &[String]) -> Result<(Duration, Self), String> {
        let (ms, parts) = parse_options(args, 60_000)?;
        let req = if parts.first().is_some_and(|a| a == "--preset") {
            if parts.len() != 2 {
                return Err("用法：exec <设备> --preset <名称>".to_owned());
            }
            let preset = PRESETS
                .iter()
                .find(|p| p.id == parts[1])
                .ok_or_else(|| "未知预设，运行 rustflows ctl exec --help 查看".to_owned())?;
            Self::Preset(preset)
        } else {
            Self::Script(script(parts)?)
        };
        Ok((Duration::from_millis(ms.max(500)), req))
    }

    fn resolve(self, ctl: &mut CtlSession) -> Result<String, String> {
        match self {
            Self::Script(command) => Ok(command),
            Self::Preset(preset) => {
                let info: serde_json::Value = serde_json::from_str(&remote_info(ctl)?)
                    .map_err(|_| "无法解析远端系统信息".to_owned())?;
                let os = info["os"].as_str().unwrap_or_default();
                ShellProfile::for_os(os)
                    .and_then(|p| preset.command(p))
                    .map(str::to_owned)
                    .ok_or_else(|| format!("远端系统 {os} 不支持预设 {}", preset.id))
            }
        }
    }
}

#[derive(Default)]
struct Output {
    data: Vec<u8>,
    truncated: bool,
}

impl Output {
    fn append(&mut self, data: &[u8]) {
        let n = data.len().min(MAX_OUTPUT - self.data.len());
        self.data.extend_from_slice(&data[..n]);
        self.truncated |= n < data.len();
    }

    fn json(&self, peer: &str, code: i32, error: &str) -> serde_json::Value {
        serde_json::json!({
            "device": peer, "ok": code == 0 && error.is_empty(), "code": code,
            "output": String::from_utf8_lossy(&self.data), "truncated": self.truncated, "error": error,
        })
    }
}

pub(super) fn run(args: &[String], json: bool) -> Result<ExitCode, String> {
    let peer = require_arg(
        args,
        0,
        "rustflows ctl exec <设备> [--timeout 毫秒] [--] <命令...>",
    )?;
    if matches!(peer, "--help" | "-h") {
        if json {
            let presets: Vec<_> = PRESETS.iter().map(|p| serde_json::json!({
                "id": p.id, "label": p.label, "windows": p.command(ShellProfile::PowerShell),
                "unix": p.command(ShellProfile::Unix), "android": p.command(ShellProfile::Android),
            })).collect();
            print_json(&serde_json::json!({"presets": presets, "max_output_bytes": MAX_OUTPUT}));
        } else {
            println!("rustflows ctl [--json] exec <设备> [--timeout 毫秒] -- <远端命令>");
            println!("rustflows ctl [--json] exec <设备> [--timeout 毫秒] --preset <名称>");
            for p in PRESETS {
                let note = if p.command(ShellProfile::Android).is_none() {
                    "（仅桌面）"
                } else {
                    ""
                };
                println!("  {:<9} {}{note}", p.id, p.label);
            }
            println!("默认按远端 Shell 语法执行。--json 保留前 4 MiB 合并输出，并返回远端退出码。");
        }
        return Ok(ExitCode::SUCCESS);
    }
    let (timeout, request) = Request::parse(&args[1..])?;
    let mut ctl = CtlSession::connect(
        peer,
        CapabilitySet::EMPTY
            .with(Capability::Terminal)
            .with(Capability::Input),
        DEFAULT_CONNECT_TIMEOUT,
    )?;
    let result = check_terminal_granted(&ctl, peer)
        .and_then(|()| request.resolve(&mut ctl))
        .and_then(|cmd| execute(&mut ctl, peer, cmd, timeout, json));
    ctl.close();
    result
}

fn execute(
    ctl: &mut CtlSession,
    peer: &str,
    command: String,
    timeout: Duration,
    json: bool,
) -> Result<ExitCode, String> {
    let id = 1;
    ctl.link
        .send(
            ChannelKind::Terminal,
            encode_shell(&ShellMsg::Exec { id, command }),
        )
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut output = Output::default();
    let mut stdout = io::stdout().lock();
    while started.elapsed() < timeout {
        if let Some(LinkEvent::Frame {
            kind: ChannelKind::Terminal,
            payload,
        }) = ctl.next_event(Duration::from_millis(30))?
            && let Some(msg) = decode_shell(&payload)
        {
            match msg {
                ShellMsg::Stdout { id: mid, data } if mid == id => {
                    if json {
                        output.append(&data);
                    } else {
                        stdout
                            .write_all(&data)
                            .and_then(|()| stdout.flush())
                            .map_err(|e| e.to_string())?;
                    }
                }
                ShellMsg::Exit {
                    id: mid,
                    code,
                    error,
                } if mid == id => {
                    drop(stdout);
                    if json {
                        print_json(&output.json(peer, code, &error));
                    } else if !error.is_empty() {
                        eprintln!("rustflows ctl exec: {error}");
                    }
                    return Ok(ExitCode::from(u8::try_from(code.min(255)).unwrap_or(1)));
                }
                _ => {}
            }
        }
    }
    let _ = ctl
        .link
        .send(ChannelKind::Terminal, encode_shell(&ShellMsg::Close { id }));
    Err(format!("远端命令执行超时（{} 毫秒）", timeout.as_millis()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn options_stop_before_shell_arguments() {
        let args = [
            "--timeout",
            "50",
            "--",
            "--preset",
            "system",
            "--timeout",
            "33",
        ]
        .map(String::from);
        let (timeout, cmd) = Request::parse(&args).unwrap();
        assert_eq!(timeout, Duration::from_millis(500));
        assert!(matches!(cmd, Request::Script(s) if s == "--preset system --timeout 33"));
        assert!(matches!(
            Request::parse(&args[3..5]),
            Ok((_, Request::Preset(_)))
        ));
        assert!(Request::parse(&args[..1]).is_err());
        assert!(Request::parse(&args[3..]).is_err());
        assert!(script(&["x".repeat(rf_session::MAX_EXEC_BYTES + 1)]).is_err());
    }

    #[test]
    fn json_output_preserves_split_utf8_and_caps_memory() {
        let mut out = Output::default();
        out.append(&[0xe4]);
        out.append(&[0xb8, 0xad]);
        let value = out.json("dev", 7, "");
        assert_eq!(value["output"], "中");
        assert_eq!(value["code"], 7);
        assert_eq!(value["ok"], false);
        out.append(&vec![b'x'; MAX_OUTPUT]);
        out.append(b"end");
        assert!(out.truncated);
        assert_eq!(out.data.len(), MAX_OUTPUT);
    }
}
