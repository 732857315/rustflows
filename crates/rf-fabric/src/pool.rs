//! 统一异构设备常驻连接池（`FleetPool`）：
//!
//! - 维护 OS 设备（macOS / Windows / Linux / Android / Meta Quest 3）的持久 TLS 1.3 长连接，
//!   自动保活心跳并复用同一连接承载命令执行、屏幕抓取、键鼠序列、文件浏览与加密端口隧道，
//!   连续操作延迟从每次重连的数百毫秒降到毫秒级；
//! - 同时一等公民接入无操作系统裸机节点（`rf-bare`：串口 / TCP / 虚拟开发板）；
//! - 统一经过 [`LeaseGuard`] 校验 AI / SI / 人类权限边界与人工一键接管门禁。

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use rf_bare::{
    BareCaps, BareDeviceSummary, BareFingerprint, BareHidReport, BareHostClient, BareKeypair,
    BareNode, ByteRing, NodeEvent, RingTransport, VirtualBareHal,
};
use rf_codec::tiles::TileDecoder;
use rf_core::{ControllerOutput, ControllerSession};
use rf_input::{DisplayId, HidUsage, InputEvent, MouseButton};
use rf_link::{ChannelKind, Fingerprint, Identity, Link, LinkEvent, PathKind, RelayService};
use rf_personal::{DeviceRecord, Personal};
use rf_platform::PlatformBackend;
use rf_proto::{Capability, CapabilitySet};
use rf_session::video::{
    CAP_TILES, CAP_TILES_V2, decode_h264, encode_caps, encode_keyframe_request, encode_pause,
    encode_select,
};
use rf_session::{
    FileBrowserMsg, ForwardSpec, LoopbackAddr, Outbox, Prefs, RelayTarget, RemoteDirListing,
    ReverseSpec, Screen, ShellMsg, SystemCtlMsg, TunnelHub, close_text, connect_smart,
    controller_config_for, decode_file_browser, decode_shell, decode_system_ctl, decode_tunnel,
    encode_list_req, encode_shell, encode_system_ctl, format_host_port, is_file_ack,
    is_file_browser_message, is_shell_message, is_system_ctl_message, is_tunnel_message,
    normalize_addr, prefs_path, wire,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::cdp::{CdpProbeResult, probe_cdp};
use crate::lease::{ActorKind, LeaseGuard};
use crate::spec::FabricSpec;
use crate::vision::{CapturedFrame, hamming_distance, pixel_diff_ratio};

const DEFAULT_DESKTOP_PORT: u16 = 47802;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);

/// 单条命令执行结构化结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecResult {
    /// 目标设备名。
    pub device: String,
    /// 是否成功启动并完成。
    pub ok: bool,
    /// 退出码（0 表示成功）。
    pub exit_code: i32,
    /// 标准输出/标准错误合并文本。
    pub stdout: String,
    /// 耗时（毫秒）。
    pub duration_ms: u64,
    /// 失败或异常说明。
    pub error: Option<String>,
}

/// 原子化键鼠自动化单步动作。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum InputStep {
    /// 移动光标到像素或归一化坐标（0..=1 自动按屏幕缩放）。
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        display: u32,
    },
    /// 单击或双击。
    Click {
        x: f64,
        y: f64,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default)]
        double: bool,
        #[serde(default)]
        display: u32,
    },
    /// 从起点拖拽到终点。
    Drag {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        #[serde(default = "default_left")]
        button: String,
        #[serde(default)]
        display: u32,
    },
    /// 发送按键或组合键（例如 `enter`、`ctrl+c`、`cmd+shift+s`）。
    Key { combo: String },
    /// 依次输入 ASCII 文本。
    Type { text: String },
    /// 步骤间精确等待（毫秒，上限 10000）。
    Sleep { ms: u64 },
}

fn default_left() -> String {
    "left".to_owned()
}

/// 活跃加密隧道全局索引记录。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveTunnelRecord {
    /// 全局隧道 ID（如 `tun-1`）。
    pub tunnel_id: String,
    /// 所属远端设备名。
    pub device: String,
    /// `"forward"` 或 `"reverse"`。
    pub mode: String,
    /// 本地监听地址或目标地址。
    pub local_addr: String,
    /// 远端主机与端口。
    pub remote_target: String,
    /// 底层 Hub 内编号。
    pub internal_id: u32,
}

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

/// 与内置 `#![no_std]` `BareNode` 联动的内存双工流（零硬件即可完整跑通真加密裸机协议）。
struct InProcessBarePipe {
    c2n: ByteRing<4096>,
    n2c: ByteRing<4096>,
    node: BareNode<1024>,
    hal: VirtualBareHal,
    ent_seq: u8,
}

impl InProcessBarePipe {
    fn new(name: &str, client_fp: BareFingerprint) -> Self {
        let mut seed = [0u8; 32];
        let mut h = Sha256::new();
        h.update(b"rf-bare-virtual-node-v1:");
        h.update(name.as_bytes());
        seed.copy_from_slice(&h.finalize());
        let node_id = BareKeypair::from_secret_bytes(seed);
        let node = BareNode::new(node_id, Some(client_fp), BareCaps(u64::MAX));
        let hal = VirtualBareHal::new(name);
        Self {
            c2n: ByteRing::new(),
            n2c: ByteRing::new(),
            node,
            hal,
            ent_seq: 1,
        }
    }

    fn pump(&mut self) {
        for _ in 0..8 {
            let seq = self.ent_seq;
            self.ent_seq = self.ent_seq.wrapping_add(1);
            let mut tr = RingTransport {
                rx: &mut self.c2n,
                tx: &mut self.n2c,
            };
            let ev = self.node.poll(&mut tr, &mut self.hal, |ent| {
                ent.fill(seq ^ 0x5A);
            });
            if matches!(ev, NodeEvent::Idle) && self.c2n.is_empty() {
                break;
            }
        }
    }
}

impl Read for InProcessBarePipe {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.pump();
        let n = self.n2c.pop_slice(buf);
        if n == 0 {
            Err(io::Error::new(io::ErrorKind::WouldBlock, "empty"))
        } else {
            Ok(n)
        }
    }
}

impl Write for InProcessBarePipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.c2n.push_slice(buf);
        self.pump();
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.pump();
        Ok(())
    }
}

/// 串口字符设备简单读写包装（支持 `/dev/tty.*`、`/dev/ttyUSB*`、`COM*`）。
struct SerialFileStream {
    file: File,
}

impl Read for SerialFileStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for SerialFileStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

struct BarePeerEntry {
    alias: String,
    transport: String,
    summary: BareDeviceSummary,
    sas_code: u32,
    client: BareHostClient<Box<dyn ReadWrite>>,
}

struct PooledPeerState {
    displays: Vec<Screen>,
    exec_waiters: HashMap<u32, Sender<ShellMsg>>,
    info_waiters: Vec<Sender<String>>,
    ls_waiters: Vec<Sender<RemoteDirListing>>,
    latest_frame: Option<(u64, CapturedFrame)>,
    frame_seq: u64,
    closed_reason: Option<String>,
}

/// 单台 OS 设备的常驻加密连接与请求多路复用器。
pub struct PooledOsPeer {
    label: String,
    fingerprint: Fingerprint,
    path_kind: PathKind,
    link: Arc<Link>,
    tunnel: Arc<TunnelHub>,
    input_tx: Sender<InputEvent>,
    stop: Arc<AtomicBool>,
    alive: Arc<AtomicBool>,
    next_exec_id: AtomicU32,
    state: Arc<(Mutex<PooledPeerState>, Condvar)>,
}

impl std::fmt::Debug for PooledOsPeer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PooledOsPeer")
            .field("label", &self.label)
            .field("path", &self.path_kind)
            .field("alive", &self.alive.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

impl PooledOsPeer {
    fn connect(
        label: String,
        link: Arc<Link>,
        requested: CapabilitySet,
        timeout: Duration,
    ) -> Result<Arc<Self>, String> {
        let mut session = ControllerSession::new(
            controller_config_for(link.path_kind(), requested),
            0,
        );
        let start = Instant::now();
        let mut active = false;
        let mut closed_reason = None;

        let pump_out = |s: &mut ControllerSession, active: &mut bool, closed: &mut Option<String>| {
            while let Some(out) = s.poll_output() {
                match out {
                    ControllerOutput::SendControl(m) => wire::send_control(&link, &m),
                    ControllerOutput::SendInput(m) => wire::send_input(&link, &m),
                    ControllerOutput::Activated { .. } => *active = true,
                    ControllerOutput::Closed { reason } => *closed = Some(close_text(reason)),
                    ControllerOutput::AwaitingConsent | ControllerOutput::InputReset { .. } => {}
                }
            }
        };

        pump_out(&mut session, &mut active, &mut closed_reason);
        while !active && closed_reason.is_none() {
            if start.elapsed() > timeout {
                link.close();
                return Err(format!("等待设备 {label} 会话握手超时"));
            }
            let now = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            match link.recv_timeout(Duration::from_millis(40)) {
                Some(LinkEvent::Frame {
                    kind: ChannelKind::Control,
                    payload,
                }) => {
                    if let Some(m) = wire::decode_control(&payload) {
                        session.handle_control(now, m);
                    }
                }
                Some(LinkEvent::Closed(why)) => {
                    return Err(format!("设备 {label} 在握手前关闭连接：{why}"));
                }
                Some(LinkEvent::Frame { .. }) | None => session.handle_timeout(now),
            }
            pump_out(&mut session, &mut active, &mut closed_reason);
        }
        if let Some(why) = closed_reason {
            link.close();
            return Err(format!("设备 {label} 拒绝或关闭了连接：{why}"));
        }

        // 先暂停默认视频推流，按需在 `capture_frame` 时唤醒抓取，极大降低常驻连接池 CPU/带宽占用！
        let _ = link.send(ChannelKind::Data, encode_pause(true));

        let tunnel = Arc::new(TunnelHub::new(link.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let alive = Arc::new(AtomicBool::new(true));
        let state = Arc::new((
            Mutex::new(PooledPeerState {
                displays: Vec::new(),
                exec_waiters: HashMap::new(),
                info_waiters: Vec::new(),
                ls_waiters: Vec::new(),
                latest_frame: None,
                frame_seq: 0,
                closed_reason: None,
            }),
            Condvar::new(),
        ));
        let (input_tx, input_rx) = mpsc::channel::<InputEvent>();

        let peer = Arc::new(Self {
            label: label.clone(),
            fingerprint: link.peer_fingerprint(),
            path_kind: link.path_kind(),
            link: link.clone(),
            tunnel: tunnel.clone(),
            input_tx,
            stop: stop.clone(),
            alive: alive.clone(),
            next_exec_id: AtomicU32::new(1),
            state: state.clone(),
        });

        let bg_link = link.clone();
        let bg_tunnel = tunnel.clone();
        let bg_state = state.clone();
        let bg_stop = stop.clone();
        let bg_alive = alive.clone();
        let _ = thread::Builder::new()
            .name(format!("rf-pool-{}", label.chars().take(12).collect::<String>()))
            .spawn(move || {
                let mut tile_dec = TileDecoder::new();
                let mut h264_dec: Option<Box<dyn rf_platform::VideoDecoder>> = None;
                while !bg_stop.load(Ordering::Acquire) {
                    let now = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                    while let Ok(ev) = input_rx.try_recv() {
                        let _ = session.send_input(now, ev);
                    }
                    match bg_link.recv_timeout(Duration::from_millis(25)) {
                        Some(LinkEvent::Frame {
                            kind: ChannelKind::Control,
                            payload,
                        }) => {
                            if let Some(m) = wire::decode_control(&payload) {
                                session.handle_control(now, m);
                            }
                        }
                        Some(LinkEvent::Frame {
                            kind: ChannelKind::Terminal,
                            payload,
                        }) if is_shell_message(&payload) => {
                            if let Some(msg) = decode_shell(&payload) {
                                let id = match &msg {
                                    ShellMsg::Stdout { id, .. } | ShellMsg::Exit { id, .. } => {
                                        Some(*id)
                                    }
                                    _ => None,
                                };
                                if let Some(exec_id) = id
                                    && let Ok(mut g) = bg_state.0.lock()
                                {
                                    let is_exit = matches!(msg, ShellMsg::Exit { .. });
                                    if let Some(tx) = g.exec_waiters.get(&exec_id) {
                                        let _ = tx.send(msg);
                                    }
                                    if is_exit {
                                        g.exec_waiters.remove(&exec_id);
                                    }
                                }
                            }
                        }
                        Some(LinkEvent::Frame {
                            kind: ChannelKind::Data,
                            payload,
                        }) => {
                            if is_tunnel_message(&payload) {
                                if let Some(msg) = decode_tunnel(&payload) {
                                    bg_tunnel.on_message(msg);
                                }
                            } else if is_system_ctl_message(&payload) {
                                if let Some(SystemCtlMsg::InfoResp(json)) =
                                    decode_system_ctl(&payload)
                                    && let Ok(mut g) = bg_state.0.lock()
                                {
                                    for tx in g.info_waiters.drain(..) {
                                        let _ = tx.send(json.clone());
                                    }
                                }
                            } else if is_file_browser_message(&payload) {
                                if let Some(FileBrowserMsg::ListResp(listing)) =
                                    decode_file_browser(&payload)
                                    && let Ok(mut g) = bg_state.0.lock()
                                {
                                    for tx in g.ls_waiters.drain(..) {
                                        let _ = tx.send(listing.clone());
                                    }
                                }
                            } else if let Some(screens) = wire::decode_displays(&payload) {
                                if let Ok(mut g) = bg_state.0.lock() {
                                    g.displays = screens;
                                    bg_state.1.notify_all();
                                }
                            } else {
                                let _ = is_file_ack(&payload);
                            }
                        }
                        Some(LinkEvent::Frame {
                            kind: ChannelKind::Video,
                            payload,
                        }) => {
                            let bgra_to_rgba = |bgra: &[u8], w: u32, h: u32| -> Option<CapturedFrame> {
                                let expected = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
                                if bgra.len() < expected {
                                    return None;
                                }
                                let mut rgba = Vec::with_capacity(expected);
                                for px in bgra[..expected].chunks_exact(4) {
                                    rgba.extend_from_slice(&[px[2], px[1], px[0], 0xFF]);
                                }
                                Some(CapturedFrame { width: w, height: h, rgba })
                            };
                            let decoded = if let Some((w, h, _, au)) = decode_h264(&payload) {
                                if h264_dec.is_none() {
                                    h264_dec = rf_platform::platform_backend().h264_decoder().ok();
                                }
                                h264_dec
                                    .as_mut()
                                    .and_then(|d| d.decode(au).ok().flatten())
                                    .and_then(|f| bgra_to_rgba(&f.data, w.min(f.width), h.min(f.height)))
                            } else if tile_dec.apply(&payload).is_ok()
                                && payload.len() >= 12
                                && (payload.starts_with(b"RFT1") || payload.starts_with(b"RFT2"))
                            {
                                let w = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
                                let h = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
                                bgra_to_rgba(tile_dec.pixels(), w, h)
                            } else {
                                None
                            };
                            if let Some(frame) = decoded
                                && let Ok(mut g) = bg_state.0.lock()
                            {
                                g.frame_seq = g.frame_seq.wrapping_add(1);
                                let seq = g.frame_seq;
                                g.latest_frame = Some((seq, frame));
                                bg_state.1.notify_all();
                            }
                        }
                        Some(LinkEvent::Closed(reason)) => {
                            if let Ok(mut g) = bg_state.0.lock() {
                                g.closed_reason = Some(reason);
                                bg_state.1.notify_all();
                            }
                            break;
                        }
                        Some(LinkEvent::Frame { .. }) | None => {}
                    }
                    session.handle_timeout(now);
                    let mut closed = false;
                    while let Some(out) = session.poll_output() {
                        match out {
                            ControllerOutput::SendControl(m) => wire::send_control(&bg_link, &m),
                            ControllerOutput::SendInput(m) => wire::send_input(&bg_link, &m),
                            ControllerOutput::Closed { reason } => {
                                if let Ok(mut g) = bg_state.0.lock() {
                                    g.closed_reason = Some(close_text(reason));
                                    bg_state.1.notify_all();
                                }
                                closed = true;
                            }
                            _ => {}
                        }
                    }
                    if closed {
                        break;
                    }
                }
                bg_alive.store(false, Ordering::Release);
                bg_tunnel.shutdown();
                bg_link.close();
            });

        Ok(peer)
    }

    /// 连接是否仍存活。
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire) && !self.link.is_closed()
    }

    /// 对端公钥指纹。
    pub const fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    /// 主动关闭并清理隧道。
    pub fn close(&self) {
        self.stop.store(true, Ordering::Release);
        self.alive.store(false, Ordering::Release);
        self.tunnel.shutdown();
        self.link.close();
    }

    /// 查询远端设备详情 JSON。
    pub fn info(&self, timeout: Duration) -> Result<serde_json::Value, String> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut g) = self.state.0.lock() {
            g.info_waiters.push(tx);
        }
        self.link
            .send(ChannelKind::Data, encode_system_ctl(&SystemCtlMsg::InfoReq))
            .map_err(|e| format!("发送设备信息查询失败：{e}"))?;
        let raw = rx
            .recv_timeout(timeout)
            .map_err(|_| format!("查询设备 {} 信息超时", self.label))?;
        serde_json::from_str(&raw).map_err(|e| format!("解析远端信息 JSON 失败：{e}"))
    }

    /// 在已复用的加密连接上执行单条命令（零握手开销）。
    pub fn exec(&self, command: &str, timeout: Duration) -> ExecResult {
        let started = Instant::now();
        let id = self.next_exec_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        if let Ok(mut g) = self.state.0.lock() {
            g.exec_waiters.insert(id, tx);
        }
        if let Err(e) = self.link.send(
            ChannelKind::Terminal,
            encode_shell(&ShellMsg::Exec {
                id,
                command: command.to_owned(),
            }),
        ) {
            return ExecResult {
                device: self.label.clone(),
                ok: false,
                exit_code: -1,
                stdout: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(format!("发送命令失败：{e}")),
            };
        }

        let deadline = Instant::now() + timeout;
        let mut out = Vec::new();
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                let _ = self
                    .link
                    .send(ChannelKind::Terminal, encode_shell(&ShellMsg::Close { id }));
                return ExecResult {
                    device: self.label.clone(),
                    ok: false,
                    exit_code: 124,
                    stdout: String::from_utf8_lossy(&out).into_owned(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(format!("命令执行超时（{}ms）", timeout.as_millis())),
                };
            }
            match rx.recv_timeout(remain.min(Duration::from_millis(200))) {
                Ok(ShellMsg::Stdout { data, .. }) => out.extend_from_slice(&data),
                Ok(ShellMsg::Exit { code, error, .. }) => {
                    return ExecResult {
                        device: self.label.clone(),
                        ok: code == 0 && error.is_empty(),
                        exit_code: code,
                        stdout: String::from_utf8_lossy(&out).into_owned(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        error: (!error.is_empty()).then_some(error),
                    };
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !self.is_alive() {
                        return ExecResult {
                            device: self.label.clone(),
                            ok: false,
                            exit_code: -1,
                            stdout: String::from_utf8_lossy(&out).into_owned(),
                            duration_ms: started.elapsed().as_millis() as u64,
                            error: Some("远端连接在执行期间中断".to_owned()),
                        };
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return ExecResult {
                        device: self.label.clone(),
                        ok: false,
                        exit_code: -1,
                        stdout: String::from_utf8_lossy(&out).into_owned(),
                        duration_ms: started.elapsed().as_millis() as u64,
                        error: Some("命令通道意外断开".to_owned()),
                    };
                }
            }
        }
    }

    /// 列举远端目录。
    pub fn ls(&self, path: &str, timeout: Duration) -> Result<RemoteDirListing, String> {
        let (tx, rx) = mpsc::channel();
        if let Ok(mut g) = self.state.0.lock() {
            g.ls_waiters.push(tx);
        }
        self.link
            .send(ChannelKind::Data, encode_list_req(path))
            .map_err(|e| format!("发送目录列表请求失败：{e}"))?;
        rx.recv_timeout(timeout)
            .map_err(|_| format!("读取设备 {} 目录超时", self.label))
    }

    /// 上传单个本地文件到远端当前接收目录。
    pub fn upload_file(&self, local_path: &Path) -> Result<(), String> {
        let mut outbox = Outbox::default();
        outbox
            .send(self.link.clone(), local_path)
            .map_err(|e| format!("上传文件 {} 失败：{e}", local_path.display()))
    }

    /// 按需唤醒视频流并抓取最新一帧完整 RGBA 画面，抓完自动暂停推流以节省资源。
    pub fn capture_frame(
        &self,
        display: u32,
        timeout: Duration,
    ) -> Result<CapturedFrame, String> {
        let prev_seq = self
            .state
            .0
            .lock()
            .map(|g| g.frame_seq)
            .unwrap_or(0);
        // 请求无损/自适应图块编码（兼容所有平台无需硬件解码器），解除暂停并请求关键帧。
        let _ = self
            .link
            .send(ChannelKind::Data, encode_caps(CAP_TILES | CAP_TILES_V2));
        let _ = self.link.send(ChannelKind::Data, encode_select(display));
        let _ = self.link.send(ChannelKind::Data, encode_pause(false));
        let _ = self.link.send(ChannelKind::Data, encode_keyframe_request());

        let deadline = Instant::now() + timeout;
        let result = {
            let mut g = self
                .state
                .0
                .lock()
                .map_err(|_| "内部锁失效".to_owned())?;
            loop {
                if let Some((seq, frame)) = &g.latest_frame
                    && *seq > prev_seq
                {
                    break Ok(frame.clone());
                }
                if let Some(why) = &g.closed_reason {
                    break Err(format!("抓屏期间连接关闭：{why}"));
                }
                let remain = deadline.saturating_duration_since(Instant::now());
                if remain.is_zero() {
                    break Err(format!("抓取设备 {} 画面超时", self.label));
                }
                match self.state.1.wait_timeout(g, remain.min(Duration::from_millis(120))) {
                    Ok((guard, _)) => g = guard,
                    Err(poisoned) => g = poisoned.into_inner().0,
                }
            }
        };
        let _ = self.link.send(ChannelKind::Data, encode_pause(true));
        result
    }

    /// 执行多步原子键鼠序列。
    pub fn input_sequence(&self, steps: &[InputStep]) -> Result<usize, String> {
        let displays = self
            .state
            .0
            .lock()
            .map(|g| g.displays.clone())
            .unwrap_or_default();

        let to_norm = |x: f64, y: f64, display: u32| -> (u16, u16) {
            let screen = displays.get(display as usize).or_else(|| displays.first());
            let nx = if (0.0..=1.0).contains(&x) && x.fract() != 0.0 {
                x
            } else if let Some(s) = screen
                && s.w > 0.0
            {
                (x / s.w).clamp(0.0, 1.0)
            } else {
                x.clamp(0.0, 1.0)
            };
            let ny = if (0.0..=1.0).contains(&y) && y.fract() != 0.0 {
                y
            } else if let Some(s) = screen
                && s.h > 0.0
            {
                (y / s.h).clamp(0.0, 1.0)
            } else {
                y.clamp(0.0, 1.0)
            };
            ((nx * 65535.0).round() as u16, (ny * 65535.0).round() as u16)
        };

        let parse_btn = |name: &str| -> MouseButton {
            match name.trim().to_ascii_lowercase().as_str() {
                "right" | "r" => MouseButton::Right,
                "middle" | "m" => MouseButton::Middle,
                _ => MouseButton::Left,
            }
        };

        let mut sent = 0usize;
        for step in steps {
            match step {
                InputStep::Move { x, y, display } => {
                    let (nx, ny) = to_norm(*x, *y, *display);
                    let _ = self.input_tx.send(InputEvent::PointerAbsolute {
                        display: DisplayId(*display),
                        x: nx,
                        y: ny,
                    });
                    sent += 1;
                }
                InputStep::Click {
                    x,
                    y,
                    button,
                    double,
                    display,
                } => {
                    let (nx, ny) = to_norm(*x, *y, *display);
                    let btn = parse_btn(button);
                    let _ = self.input_tx.send(InputEvent::PointerAbsolute {
                        display: DisplayId(*display),
                        x: nx,
                        y: ny,
                    });
                    let count = if *double { 2 } else { 1 };
                    for _ in 0..count {
                        let _ = self.input_tx.send(InputEvent::Button {
                            button: btn,
                            pressed: true,
                        });
                        thread::sleep(Duration::from_millis(25));
                        let _ = self.input_tx.send(InputEvent::Button {
                            button: btn,
                            pressed: false,
                        });
                        thread::sleep(Duration::from_millis(35));
                    }
                    sent += 1;
                }
                InputStep::Drag {
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    button,
                    display,
                } => {
                    let (sx, sy) = to_norm(*from_x, *from_y, *display);
                    let (ex, ey) = to_norm(*to_x, *to_y, *display);
                    let btn = parse_btn(button);
                    let _ = self.input_tx.send(InputEvent::PointerAbsolute {
                        display: DisplayId(*display),
                        x: sx,
                        y: sy,
                    });
                    let _ = self.input_tx.send(InputEvent::Button {
                        button: btn,
                        pressed: true,
                    });
                    thread::sleep(Duration::from_millis(30));
                    for i in 1..=6u32 {
                        let ix = sx as i32 + ((ex as i32 - sx as i32) * i as i32) / 6;
                        let iy = sy as i32 + ((ey as i32 - sy as i32) * i as i32) / 6;
                        let _ = self.input_tx.send(InputEvent::PointerAbsolute {
                            display: DisplayId(*display),
                            x: ix.clamp(0, 65535) as u16,
                            y: iy.clamp(0, 65535) as u16,
                        });
                        thread::sleep(Duration::from_millis(16));
                    }
                    let _ = self.input_tx.send(InputEvent::Button {
                        button: btn,
                        pressed: false,
                    });
                    sent += 1;
                }
                InputStep::Key { combo } => {
                    let usages = parse_key_combo(combo)?;
                    for &u in &usages {
                        let _ = self.input_tx.send(InputEvent::key_down(u));
                    }
                    thread::sleep(Duration::from_millis(25));
                    for &u in usages.iter().rev() {
                        let _ = self.input_tx.send(InputEvent::key_up(u));
                    }
                    sent += 1;
                }
                InputStep::Type { text } => {
                    for ch in text.chars() {
                        if let Some((shift, usage)) = ascii_to_hid(ch) {
                            if shift {
                                let _ = self.input_tx.send(InputEvent::key_down(HidUsage::LEFT_SHIFT));
                            }
                            let _ = self.input_tx.send(InputEvent::key_down(usage));
                            thread::sleep(Duration::from_millis(12));
                            let _ = self.input_tx.send(InputEvent::key_up(usage));
                            if shift {
                                let _ = self.input_tx.send(InputEvent::key_up(HidUsage::LEFT_SHIFT));
                            }
                        }
                    }
                    sent += 1;
                }
                InputStep::Sleep { ms } => {
                    thread::sleep(Duration::from_millis((*ms).min(10_000)));
                    sent += 1;
                }
            }
        }
        Ok(sent)
    }

    /// 打开正向加密隧道。
    pub fn open_forward(
        &self,
        local_bind: SocketAddr,
        remote_host: &str,
        remote_port: u16,
    ) -> Result<ForwardSpec, String> {
        self.tunnel
            .open_forward(local_bind, remote_host, remote_port)
    }

    /// 打开反向加密隧道。
    pub fn open_reverse(
        &self,
        remote_port: u16,
        local_target: LoopbackAddr,
        timeout: Duration,
    ) -> Result<ReverseSpec, String> {
        self.tunnel.open_reverse(remote_port, local_target, timeout)
    }
}

/// 异构多设备常驻编排池（供 `rustflows daemon`、`rustflows mcp`、`rustflows fabric` 与 `rustflows ctl` 共享）。
pub struct FleetPool {
    data_dir: PathBuf,
    identity: Arc<Identity>,
    personal: Personal,
    bare_client_id: BareKeypair,
    os_peers: Mutex<HashMap<String, Arc<PooledOsPeer>>>,
    bare_peers: Mutex<HashMap<String, Arc<Mutex<BarePeerEntry>>>>,
    tunnels: Mutex<HashMap<String, ActiveTunnelRecord>>,
    active_fabric: Mutex<Option<FabricSpec>>,
    next_tun_id: AtomicU32,
    leases: Arc<LeaseGuard>,
}

impl std::fmt::Debug for FleetPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FleetPool")
            .field("data_dir", &self.data_dir)
            .finish_non_exhaustive()
    }
}

impl FleetPool {
    /// 打开指定数据目录对应的设备池（只读账号目录，不篡改 GUI 主进程发布的服务端口）。
    pub fn open(data_dir: PathBuf) -> Result<Self, String> {
        let (identity, _) = rf_session::load_device_identity(&data_dir.join("identity"))
            .map_err(|e| format!("无法加载设备身份：{e}"))?;
        let profile = rf_platform::device_profile();
        let personal = Personal::open(&data_dir, &profile.os_label);
        personal.set_publish_self(false);

        // 从设备指纹稳定派生裸机侧控制端 X25519 静态密钥，确保重连时裸机固定指纹保持不变。
        let mut bare_seed = [0u8; 32];
        let mut h = Sha256::new();
        h.update(b"rf-bare-client-identity-v1:");
        h.update(identity.fingerprint().to_string().as_bytes());
        bare_seed.copy_from_slice(&h.finalize());
        let bare_client_id = BareKeypair::from_secret_bytes(bare_seed);

        Ok(Self {
            data_dir,
            identity: Arc::new(identity),
            personal,
            bare_client_id,
            os_peers: Mutex::new(HashMap::new()),
            bare_peers: Mutex::new(HashMap::new()),
            tunnels: Mutex::new(HashMap::new()),
            active_fabric: Mutex::new(None),
            next_tun_id: AtomicU32::new(1),
            leases: Arc::new(LeaseGuard::new()),
        })
    }

    /// 访问租约与人工接管门禁。
    pub fn leases(&self) -> Arc<LeaseGuard> {
        self.leases.clone()
    }

    /// 本机数据目录。
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 本机设备指纹。
    pub fn local_fingerprint(&self) -> Fingerprint {
        self.identity.fingerprint()
    }

    /// 本机用于连接无 OS 裸机设备的 X25519 公钥指纹。
    pub fn bare_client_fingerprint(&self) -> BareFingerprint {
        self.bare_client_id.fingerprint()
    }

    fn resolve_alias(&self, spec: &str) -> Vec<String> {
        if let Ok(g) = self.active_fabric.lock()
            && let Some(fab) = g.as_ref()
        {
            return fab.resolve_targets(spec);
        }
        vec![spec.trim().to_owned()]
    }

    /// 列出全部 OS 设备、已连接暖池状态、已挂载无 OS 裸机设备与活跃工作台角色。
    pub fn fleet_list(&self, sync: bool, probe: bool) -> serde_json::Value {
        if sync {
            self.personal.sync();
            let deadline = Instant::now() + Duration::from_secs(4);
            while Instant::now() < deadline {
                let v = self.personal.view();
                if v.synced && !v.busy {
                    break;
                }
                thread::sleep(Duration::from_millis(80));
            }
        }
        let me = self.personal.me();
        let view = self.personal.view();
        let pooled_keys: HashMap<String, (bool, String)> = self
            .os_peers
            .lock()
            .map(|g| {
                g.iter()
                    .map(|(k, p)| (k.clone(), (p.is_alive(), p.path_kind.label().to_owned())))
                    .collect()
            })
            .unwrap_or_default();

        let local_v4 = if probe {
            rf_personal::lan_ipv4_addresses()
        } else {
            Vec::new()
        };
        let os_devices: Vec<serde_json::Value> = view
            .devices
            .iter()
            .map(|dev| {
                let key = dev.name.to_ascii_lowercase();
                let (pooled, path) = pooled_keys
                    .get(&key)
                    .cloned()
                    .unwrap_or((false, String::new()));
                let online = if pooled {
                    Some(true)
                } else if probe {
                    Some(probe_device(dev, &local_v4))
                } else {
                    None
                };
                serde_json::json!({
                    "name": dev.name,
                    "kind": "os",
                    "os": dev.os,
                    "fingerprint": dev.fingerprint,
                    "addrs": dev.addrs,
                    "services": dev.services,
                    "online": online,
                    "pooled": pooled,
                    "path": path,
                })
            })
            .collect();

        let bare_devices: Vec<serde_json::Value> = self
            .bare_peers
            .lock()
            .map(|g| {
                g.values()
                    .filter_map(|arc| arc.lock().ok())
                    .map(|b| {
                        let fp_hex = b.summary.fingerprint.to_hex();
                        let fp_str = std::str::from_utf8(&fp_hex).unwrap_or("");
                        serde_json::json!({
                            "alias": b.alias,
                            "name": b.summary.name,
                            "kind": "bare",
                            "os": "none (no_std)",
                            "arch": b.summary.arch,
                            "firmware": b.summary.firmware,
                            "transport": b.transport,
                            "fingerprint": fp_str,
                            "sas_code": format!("{:06}", b.sas_code),
                            "caps": b.summary.caps.0,
                            "fb": [b.summary.fb_width, b.summary.fb_height],
                            "online": true,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();

        let fabric_meta = self.active_fabric.lock().ok().and_then(|g| {
            g.as_ref().map(|f| {
                serde_json::json!({
                    "name": f.name,
                    "description": f.description,
                    "roles": f.roles,
                    "groups": f.groups,
                })
            })
        });

        let bare_fp_hex = self.bare_client_id.fingerprint().to_hex();
        let bare_fp = std::str::from_utf8(&bare_fp_hex).unwrap_or("");
        serde_json::json!({
            "self": {
                "name": me.name,
                "os": me.os,
                "fingerprint": me.fingerprint,
                "bare_client_fingerprint": bare_fp,
            },
            "os_devices": os_devices,
            "bare_devices": bare_devices,
            "tunnels": self.list_tunnels(),
            "fabric": fabric_meta,
        })
    }

    fn get_or_connect_os(&self, spec: &str) -> Result<Arc<PooledOsPeer>, String> {
        let resolved = self.resolve_alias(spec);
        let target_spec = resolved.first().map(String::as_str).unwrap_or(spec);
        let key = target_spec.trim().to_ascii_lowercase();

        if let Ok(g) = self.os_peers.lock()
            && let Some(peer) = g.get(&key)
            && peer.is_alive()
        {
            return Ok(peer.clone());
        }

        let (label, targets, expected, relay, use_git) = self.resolve_os_target(target_spec)?;
        let git_conn: Option<rf_session::GitConnector> = if use_git && expected.is_some() {
            let p = self.personal.clone();
            Some(Box::new(
                move |id: Arc<Identity>,
                      fp: Fingerprint,
                      waker: Option<rf_link::Waker>,
                      relay_opt: Option<RelayTarget>| {
                    let relay_cb = relay_opt.map(|r| {
                        let id2 = id.clone();
                        let w2 = waker.clone();
                        move || {
                            rf_link::connect_via_relay(
                                &r.addr,
                                fp,
                                r.service,
                                r.token.as_deref(),
                                &id2,
                                w2,
                            )
                        }
                    });
                    p.connect_via_git("desktop", fp, &id, waker, relay_cb)
                },
            ))
        } else {
            None
        };
        let connecting = connect_smart(
            targets,
            relay,
            git_conn,
            self.identity.clone(),
            expected,
            None,
            String::new(),
        )
        .map_err(|e| format!("无法发起连接 {label}：{e}"))?;
        let link = connecting
            .rx
            .recv_timeout(CONNECT_TIMEOUT)
            .map_err(|_| format!("连接设备 {label} 超时"))?
            .map_err(|e| format!("无法连接设备 {label}：{e}"))?;

        let requested = CapabilitySet::EMPTY
            .with(Capability::View)
            .with(Capability::Input)
            .with(Capability::Terminal)
            .with(Capability::FileIn)
            .with(Capability::FileOut)
            .with(Capability::DeviceAdmin);
        let peer = PooledOsPeer::connect(label.clone(), Arc::new(link), requested, CONNECT_TIMEOUT)?;
        if let Ok(mut g) = self.os_peers.lock() {
            g.insert(key, peer.clone());
            g.insert(label.to_ascii_lowercase(), peer.clone());
        }
        Ok(peer)
    }

    #[allow(clippy::type_complexity)]
    fn resolve_os_target(
        &self,
        spec: &str,
    ) -> Result<(String, Vec<String>, Option<Fingerprint>, Option<RelayTarget>, bool), String> {
        let q = spec.trim();
        let prefs = Prefs::load(&prefs_path(&self.data_dir));
        let view = self.personal.view();
        let lower = q.to_ascii_lowercase();

        let matched = view
            .devices
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(q))
            .cloned()
            .or_else(|| {
                if lower.len() >= 6 && lower.chars().all(|c| c.is_ascii_hexdigit()) {
                    view.devices
                        .iter()
                        .find(|d| d.fingerprint.to_ascii_lowercase().starts_with(&lower))
                        .cloned()
                } else {
                    None
                }
            });

        if let Some(dev) = matched {
            let fp = Fingerprint::parse(&dev.fingerprint)
                .map_err(|e| format!("设备 {} 指纹无效：{e}", dev.name))?;
            let port = dev
                .services
                .get("desktop")
                .or_else(|| dev.services.get("kvm"))
                .copied()
                .unwrap_or(DEFAULT_DESKTOP_PORT);
            let local_v4 = rf_personal::lan_ipv4_addresses();
            let mut targets: Vec<String> =
                rf_personal::sort_peer_addrs_with_local(&dev.addrs, &local_v4)
                    .into_iter()
                    .filter_map(|raw| {
                        let ip = raw.parse::<IpAddr>().ok()?;
                        if ip.is_loopback() || ip.is_unspecified() {
                            return None;
                        }
                        format_host_port(&raw, port)
                    })
                    .collect();
            if targets.is_empty()
                && let Some(first) = dev.addrs.first()
                && let Some(hp) = format_host_port(first, port)
            {
                targets.push(hp);
            }
            let relay_addr = dev
                .relay
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| prefs.relay_addr());
            let relay = relay_addr.map(|addr| RelayTarget {
                addr,
                service: RelayService::Desktop,
                token: prefs.relay_secret(),
            });
            return Ok((dev.name, targets, Some(fp), relay, true));
        }

        // 支持直接传 IP[:端口]（例如测试机或本机多实例回环地址 `127.0.0.1:47812`）。
        if let Some(addr) = normalize_addr(q, DEFAULT_DESKTOP_PORT) {
            return Ok((q.to_owned(), vec![addr], None, None, false));
        }
        Err(format!("未找到设备或有效地址：{q}"))
    }

    fn is_local_alias(spec: &str) -> bool {
        matches!(
            spec.trim().to_ascii_lowercase().as_str(),
            "local" | "self" | "localhost"
        )
    }

    fn find_bare(&self, alias: &str) -> Option<Arc<Mutex<BarePeerEntry>>> {
        let key = alias.trim().to_ascii_lowercase();
        self.bare_peers.lock().ok()?.get(&key).cloned()
    }

    /// 挂载一台无操作系统裸机设备（`virtual://<name>`、`tcp://<host>:<port>`、`serial://<path>[@<baud>]`）。
    pub fn bare_attach(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        alias: &str,
        transport: &str,
        expected_fp: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        self.leases.authorize(lease_id, kind, alias, "bare_attach")?;

        let pinned = match expected_fp {
            Some(s) if !s.trim().is_empty() => Some(
                BareFingerprint::parse_hex(s)
                    .ok_or_else(|| format!("无效的 64 位裸机指纹：{s}"))?,
            ),
            _ => None,
        };

        let stream: Box<dyn ReadWrite> = if let Some(vname) = transport.strip_prefix("virtual://") {
            let name = if vname.is_empty() { alias } else { vname };
            Box::new(InProcessBarePipe::new(
                name,
                self.bare_client_id.fingerprint(),
            ))
        } else if let Some(addr) = transport.strip_prefix("tcp://") {
            let tcp = TcpStream::connect(addr)
                .map_err(|e| format!("无法连接裸机 TCP 端点 {addr}：{e}"))?;
            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(Duration::from_millis(200)));
            let _ = tcp.set_write_timeout(Some(Duration::from_secs(3)));
            Box::new(tcp)
        } else if let Some(rest) = transport.strip_prefix("serial://") {
            let (path, baud) = rest.split_once('@').unwrap_or((rest, "115200"));
            configure_serial_port(path, baud);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .map_err(|e| format!("无法打开串口 {path}：{e}"))?;
            Box::new(SerialFileStream { file })
        } else {
            return Err(format!(
                "不支持的裸机传输地址：{transport}（支持 virtual://、tcp://、serial://）"
            ));
        };

        let mut client = BareHostClient::new(stream);
        let summary = client
            .connect(&self.bare_client_id, pinned, Duration::from_secs(5))
            .map_err(|e| format!("裸机设备 {alias} 握手认证失败：{e}"))?;
        let sas_code = client.sas_code().unwrap_or(0);
        let fp_hex = summary.fingerprint.to_hex();
        let fp_str = std::str::from_utf8(&fp_hex).unwrap_or("").to_owned();

        let entry = Arc::new(Mutex::new(BarePeerEntry {
            alias: alias.to_owned(),
            transport: transport.to_owned(),
            summary: summary.clone(),
            sas_code,
            client,
        }));
        if let Ok(mut g) = self.bare_peers.lock() {
            g.insert(alias.trim().to_ascii_lowercase(), entry);
        }

        self.leases.record_audit(
            actor,
            kind,
            alias,
            "bare_attach",
            true,
            started.elapsed().as_millis() as u64,
            format!("attached {transport}"),
        );

        Ok(serde_json::json!({
            "alias": alias,
            "name": summary.name,
            "arch": summary.arch,
            "firmware": summary.firmware,
            "transport": transport,
            "fingerprint": fp_str,
            "sas_code": format!("{sas_code:06}"),
            "caps": summary.caps.0,
            "fb": [summary.fb_width, summary.fb_height],
        }))
    }

    /// 裸机串口收发与期待子串等待（`expect` 为空时直接收发一次）。
    #[allow(clippy::too_many_arguments)]
    pub fn bare_serial(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        alias: &str,
        tx: &str,
        expect: Option<&str>,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        self.leases.authorize(lease_id, kind, alias, "bare_serial")?;
        let resolved = self.resolve_alias(alias);
        let key = resolved.first().map(String::as_str).unwrap_or(alias);
        let arc = self
            .find_bare(key)
            .ok_or_else(|| format!("裸机设备 {alias} 未挂载（先调用 bare_attach）"))?;
        let mut guard = arc.lock().map_err(|_| "裸机锁失效".to_owned())?;
        let output = if let Some(exp) = expect.filter(|s| !s.is_empty()) {
            guard
                .client
                .serial_expect(tx.as_bytes(), exp, timeout)
                .map_err(|e| format!("裸机串口等待 '{exp}' 失败：{e}"))?
        } else {
            let bytes = guard
                .client
                .serial_exchange(tx.as_bytes(), timeout)
                .map_err(|e| format!("裸机串口收发失败：{e}"))?;
            String::from_utf8_lossy(&bytes).into_owned()
        };
        self.leases.record_audit(
            actor,
            kind,
            alias,
            "bare_serial",
            true,
            started.elapsed().as_millis() as u64,
            format!("tx={}B rx={}B", tx.len(), output.len()),
        );
        Ok(serde_json::json!({
            "device": alias,
            "rx": output,
            "duration_ms": started.elapsed().as_millis() as u64,
        }))
    }

    /// 裸机 GPIO 读/写。
    #[allow(clippy::too_many_arguments)]
    pub fn bare_gpio(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        alias: &str,
        pin: u16,
        write_high: Option<bool>,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        self.leases.authorize(lease_id, kind, alias, "bare_gpio")?;
        let resolved = self.resolve_alias(alias);
        let key = resolved.first().map(String::as_str).unwrap_or(alias);
        let arc = self
            .find_bare(key)
            .ok_or_else(|| format!("裸机设备 {alias} 未挂载"))?;
        let mut guard = arc.lock().map_err(|_| "裸机锁失效".to_owned())?;
        let state = match write_high {
            Some(high) => guard
                .client
                .gpio_write(pin, high, timeout)
                .map_err(|e| format!("GPIO 写入失败：{e}"))?,
            None => guard
                .client
                .gpio_read(pin, timeout)
                .map_err(|e| format!("GPIO 读取失败：{e}"))?,
        };
        self.leases.record_audit(
            actor,
            kind,
            alias,
            "bare_gpio",
            true,
            started.elapsed().as_millis() as u64,
            format!("pin={pin} high={state}"),
        );
        Ok(serde_json::json!({
            "device": alias,
            "pin": pin,
            "high": state,
        }))
    }

    /// 裸机原始 USB-HID 注入（BIOS / 无 OS 硬件 KVM）。
    pub fn bare_hid(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        alias: &str,
        report: BareHidReport,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        self.leases.authorize(lease_id, kind, alias, "bare_hid")?;
        let resolved = self.resolve_alias(alias);
        let key = resolved.first().map(String::as_str).unwrap_or(alias);
        let arc = self
            .find_bare(key)
            .ok_or_else(|| format!("裸机设备 {alias} 未挂载"))?;
        let mut guard = arc.lock().map_err(|_| "裸机锁失效".to_owned())?;
        guard
            .client
            .hid_inject(report, timeout)
            .map_err(|e| format!("裸机 HID 注入失败：{e}"))?;
        self.leases.record_audit(
            actor,
            kind,
            alias,
            "bare_hid",
            true,
            started.elapsed().as_millis() as u64,
            format!("{report:?}"),
        );
        Ok(serde_json::json!({
            "device": alias,
            "ok": true,
        }))
    }

    /// 裸机内存/MMIO 读写调试。
    #[allow(clippy::too_many_arguments)]
    pub fn bare_mem(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        alias: &str,
        addr: u64,
        read_len: u16,
        write_hex: Option<&str>,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        self.leases.authorize(lease_id, kind, alias, "bare_mem")?;
        let resolved = self.resolve_alias(alias);
        let key = resolved.first().map(String::as_str).unwrap_or(alias);
        let arc = self
            .find_bare(key)
            .ok_or_else(|| format!("裸机设备 {alias} 未挂载"))?;
        let mut guard = arc.lock().map_err(|_| "裸机锁失效".to_owned())?;
        if let Some(hex_str) = write_hex {
            let bytes = decode_hex_bytes(hex_str)?;
            let wrote = guard
                .client
                .mem_write(addr, &bytes, timeout)
                .map_err(|e| format!("裸机内存写入失败：{e}"))?;
            self.leases.record_audit(
                actor,
                kind,
                alias,
                "bare_mem",
                true,
                started.elapsed().as_millis() as u64,
                format!("write {addr:#x} {wrote}B"),
            );
            return Ok(serde_json::json!({
                "device": alias,
                "addr": format!("{addr:#x}"),
                "written": wrote,
            }));
        }
        let data = guard
            .client
            .mem_read(addr, read_len.clamp(1, 512), timeout)
            .map_err(|e| format!("裸机内存读取失败：{e}"))?;
        let hex: String = data.iter().map(|b| format!("{b:02x}")).collect();
        self.leases.record_audit(
            actor,
            kind,
            alias,
            "bare_mem",
            true,
            started.elapsed().as_millis() as u64,
            format!("read {addr:#x} {}B", data.len()),
        );
        Ok(serde_json::json!({
            "device": alias,
            "addr": format!("{addr:#x}"),
            "len": data.len(),
            "hex": hex,
            "ascii": String::from_utf8_lossy(&data),
        }))
    }

    /// 跨多台设备（支持角色、分组 `@group`、`local`、OS 设备与裸机监视器）并发执行命令并聚合结果。
    pub fn fleet_exec(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        targets: &[String],
        command: &str,
        timeout: Duration,
    ) -> Result<Vec<ExecResult>, String> {
        let mut expanded = Vec::new();
        for t in targets {
            expanded.extend(self.resolve_alias(t));
        }
        if expanded.is_empty() {
            return Err("未指定执行目标设备".to_owned());
        }
        for dev in &expanded {
            self.leases.authorize(lease_id, kind, dev, "fleet_exec")?;
        }

        let results: Vec<ExecResult> = thread::scope(|s| {
            let handles: Vec<_> = expanded
                .iter()
                .map(|dev| {
                    let dev_name = dev.clone();
                    s.spawn(move || self.exec_single(&dev_name, command, timeout))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| ExecResult {
                        device: "unknown".to_owned(),
                        ok: false,
                        exit_code: -1,
                        stdout: String::new(),
                        duration_ms: 0,
                        error: Some("工作线程异常退出".to_owned()),
                    })
                })
                .collect()
        });

        for r in &results {
            self.leases.record_audit(
                actor,
                kind,
                &r.device,
                "fleet_exec",
                r.ok,
                r.duration_ms,
                format!("exit={}", r.exit_code),
            );
        }
        Ok(results)
    }

    fn exec_single(&self, dev: &str, command: &str, timeout: Duration) -> ExecResult {
        let started = Instant::now();
        if Self::is_local_alias(dev) {
            return exec_local_shell(dev, command);
        }
        if let Some(bare) = self.find_bare(dev) {
            let res = bare
                .lock()
                .map_err(|_| "裸机锁失效".to_owned())
                .and_then(|mut g| {
                    g.client
                        .monitor_exec(command, timeout)
                        .map_err(|e| e.to_string())
                });
            return match res {
                Ok(out) => ExecResult {
                    device: dev.to_owned(),
                    ok: true,
                    exit_code: 0,
                    stdout: out,
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: None,
                },
                Err(e) => ExecResult {
                    device: dev.to_owned(),
                    ok: false,
                    exit_code: -1,
                    stdout: String::new(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    error: Some(e),
                },
            };
        }
        match self.get_or_connect_os(dev) {
            Ok(peer) => peer.exec(command, timeout),
            Err(e) => ExecResult {
                device: dev.to_owned(),
                ok: false,
                exit_code: -1,
                stdout: String::new(),
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(e),
            },
        }
    }

    /// 查询单台设备详情（OS 设备 / 本机 / 无 OS 裸机）。
    pub fn fleet_info(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "fleet_info")?;

        let val = if Self::is_local_alias(target) {
            let me = self.personal.me();
            let backend = rf_platform::platform_backend();
            serde_json::json!({
                "device": me.name,
                "kind": "local",
                "os": me.os,
                "version": env!("CARGO_PKG_VERSION"),
                "fingerprint": me.fingerprint,
                "backend": backend.info().name,
            })
        } else if let Some(bare) = self.find_bare(target) {
            let mut g = bare.lock().map_err(|_| "裸机锁失效".to_owned())?;
            let summary = g
                .client
                .info(timeout)
                .map_err(|e| format!("读取裸机信息失败：{e}"))?;
            let fp_hex = summary.fingerprint.to_hex();
            serde_json::json!({
                "device": g.alias,
                "kind": "bare",
                "name": summary.name,
                "arch": summary.arch,
                "firmware": summary.firmware,
                "fingerprint": std::str::from_utf8(&fp_hex).unwrap_or(""),
                "sas_code": format!("{:06}", g.sas_code),
                "caps": summary.caps.0,
                "fb": [summary.fb_width, summary.fb_height],
            })
        } else {
            let peer = self.get_or_connect_os(target)?;
            peer.info(timeout)?
        };

        self.leases.record_audit(
            actor,
            kind,
            target,
            "fleet_info",
            true,
            started.elapsed().as_millis() as u64,
            "ok",
        );
        Ok(val)
    }

    /// 截取设备画面（支持 OS 远程桌面与裸机 OLED 帧缓冲）、裁剪、计算 SHA-256 / 感知 dHash、保存 PNG 或返回 Base64。
    #[allow(clippy::too_many_arguments)]
    pub fn screen_capture(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        display: u32,
        crop: Option<[u32; 4]>,
        save_path: Option<&Path>,
        include_base64: bool,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases
            .authorize(lease_id, kind, target, "screen_capture")?;

        let raw_frame = self.fetch_frame_raw(target, display, timeout)?;
        let frame = if let Some([x, y, w, h]) = crop {
            raw_frame.crop(x, y, w, h)
        } else {
            raw_frame
        };
        let sha = frame.sha256_hex();
        let dhash = format!("{:016x}", frame.dhash_64());
        let png_bytes = frame.encode_png()?;
        if let Some(p) = save_path {
            std::fs::write(p, &png_bytes)
                .map_err(|e| format!("保存截屏 {} 失败：{e}", p.display()))?;
        }
        let b64 = include_base64
            .then(|| base64::engine::general_purpose::STANDARD.encode(&png_bytes));

        self.leases.record_audit(
            actor,
            kind,
            target,
            "screen_capture",
            true,
            started.elapsed().as_millis() as u64,
            format!("{}x{}", frame.width, frame.height),
        );
        Ok(serde_json::json!({
            "device": target,
            "width": frame.width,
            "height": frame.height,
            "png_bytes": png_bytes.len(),
            "sha256": sha,
            "dhash": dhash,
            "saved_path": save_path.map(|p| p.display().to_string()),
            "png_base64": b64,
        }))
    }

    fn fetch_frame_raw(
        &self,
        target: &str,
        display: u32,
        timeout: Duration,
    ) -> Result<CapturedFrame, String> {
        if let Some(bare) = self.find_bare(target) {
            let mut g = bare.lock().map_err(|_| "裸机锁失效".to_owned())?;
            let w = u32::from(g.summary.fb_width);
            let h = u32::from(g.summary.fb_height);
            if w == 0 || h == 0 {
                return Err(format!("裸机设备 {target} 未声明帧缓冲"));
            }
            let total_bytes = (w * h).div_ceil(8) as usize;
            let mut raw = Vec::with_capacity(total_bytes);
            let mut off = 0u32;
            while raw.len() < total_bytes {
                let want = (total_bytes - raw.len()).min(256) as u16;
                let chunk = g
                    .client
                    .framebuffer_read(off, want, timeout)
                    .map_err(|e| format!("读取裸机帧缓冲失败：{e}"))?;
                if chunk.is_empty() {
                    break;
                }
                off += chunk.len() as u32;
                raw.extend_from_slice(&chunk);
            }
            let mut rgba = vec![0u8; (w * h * 4) as usize];
            for idx in 0..(w * h) as usize {
                let byte = raw.get(idx / 8).copied().unwrap_or(0);
                let on = (byte >> (7 - (idx % 8))) & 1 != 0;
                let v = if on { 255 } else { 0 };
                rgba[idx * 4] = v;
                rgba[idx * 4 + 1] = v;
                rgba[idx * 4 + 2] = v;
                rgba[idx * 4 + 3] = 255;
            }
            return Ok(CapturedFrame {
                width: w,
                height: h,
                rgba,
            });
        }
        let peer = self.get_or_connect_os(target)?;
        peer.capture_frame(display, timeout)
    }

    /// 等待设备画面发生变化（`"change"`）或趋于稳定（`"stable"`），用于确定性 UI/游戏/应用测试。
    #[allow(clippy::too_many_arguments)]
    pub fn screen_wait(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        mode: &str,
        display: u32,
        crop: Option<[u32; 4]>,
        diff_threshold: f64,
        stable_ms: u64,
        timeout_ms: u64,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "screen_wait")?;

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.clamp(200, 120_000));
        let capture = || -> Result<CapturedFrame, String> {
            let f = self.fetch_frame_raw(target, display, Duration::from_secs(6))?;
            Ok(if let Some([x, y, w, h]) = crop {
                f.crop(x, y, w, h)
            } else {
                f
            })
        };

        let mut prev = capture()?;
        let mut stable_since = Instant::now();
        let mut samples = 1u32;
        let wait_stable = mode.eq_ignore_ascii_case("stable");

        loop {
            if Instant::now() >= deadline {
                return Err(format!(
                    "等待设备 {target} 画面 {mode} 超时（采样 {samples} 帧）"
                ));
            }
            thread::sleep(Duration::from_millis(160));
            let cur = capture()?;
            samples += 1;
            let diff = pixel_diff_ratio(&prev, &cur, 10);
            let hdist = hamming_distance(prev.dhash_64(), cur.dhash_64());
            if wait_stable {
                if diff <= diff_threshold && hdist <= 2 {
                    if stable_since.elapsed() >= Duration::from_millis(stable_ms) {
                        self.leases.record_audit(
                            actor,
                            kind,
                            target,
                            "screen_wait",
                            true,
                            started.elapsed().as_millis() as u64,
                            format!("stable samples={samples}"),
                        );
                        return Ok(serde_json::json!({
                            "device": target,
                            "mode": "stable",
                            "matched": true,
                            "samples": samples,
                            "diff_ratio": diff,
                            "dhash": format!("{:016x}", cur.dhash_64()),
                            "elapsed_ms": started.elapsed().as_millis() as u64,
                        }));
                    }
                } else {
                    stable_since = Instant::now();
                }
            } else if diff >= diff_threshold || hdist >= 4 {
                self.leases.record_audit(
                    actor,
                    kind,
                    target,
                    "screen_wait",
                    true,
                    started.elapsed().as_millis() as u64,
                    format!("changed diff={diff:.4}"),
                );
                return Ok(serde_json::json!({
                    "device": target,
                    "mode": "change",
                    "matched": true,
                    "samples": samples,
                    "diff_ratio": diff,
                    "hamming_distance": hdist,
                    "dhash": format!("{:016x}", cur.dhash_64()),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                }));
            }
            prev = cur;
        }
    }

    /// 执行键鼠自动化动作序列。
    pub fn input_sequence(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        steps: &[InputStep],
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases
            .authorize(lease_id, kind, target, "input_sequence")?;

        let peer = self.get_or_connect_os(target)?;
        let executed = peer.input_sequence(steps)?;
        self.leases.record_audit(
            actor,
            kind,
            target,
            "input_sequence",
            true,
            started.elapsed().as_millis() as u64,
            format!("steps={executed}"),
        );
        Ok(serde_json::json!({
            "device": target,
            "steps_executed": executed,
            "duration_ms": started.elapsed().as_millis() as u64,
        }))
    }

    /// 列举远端或本机目录。
    pub fn fs_list(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        path: &str,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "fs_list")?;

        let listing = if Self::is_local_alias(target) {
            rf_session::list_local_dir(path)
        } else {
            let peer = self.get_or_connect_os(target)?;
            peer.ls(path, timeout)?
        };
        let entries: Vec<serde_json::Value> = listing
            .entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "name": e.name,
                    "is_dir": e.is_dir,
                    "size": e.size,
                })
            })
            .collect();
        self.leases.record_audit(
            actor,
            kind,
            target,
            "fs_list",
            listing.error.is_none(),
            started.elapsed().as_millis() as u64,
            format!("entries={}", entries.len()),
        );
        Ok(serde_json::json!({
            "device": target,
            "path": listing.path,
            "error": listing.error,
            "entries": entries,
        }))
    }

    /// 上传单个本地文件或增量同步目录中的普通文件到远端设备。
    pub fn fs_upload(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        local_path: &Path,
    ) -> Result<serde_json::Value, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "fs_transfer")?;

        let peer = self.get_or_connect_os(target)?;
        let mut uploaded = Vec::new();
        if local_path.is_file() {
            peer.upload_file(local_path)?;
            uploaded.push(local_path.display().to_string());
        } else if local_path.is_dir() {
            let entries = std::fs::read_dir(local_path)
                .map_err(|e| format!("无法读取目录 {}：{e}", local_path.display()))?;
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_file() {
                    peer.upload_file(&p)?;
                    uploaded.push(p.display().to_string());
                }
            }
        } else {
            return Err(format!("本地路径不存在：{}", local_path.display()));
        }
        self.leases.record_audit(
            actor,
            kind,
            target,
            "fs_transfer",
            true,
            started.elapsed().as_millis() as u64,
            format!("uploaded={}", uploaded.len()),
        );
        Ok(serde_json::json!({
            "device": target,
            "uploaded": uploaded,
            "duration_ms": started.elapsed().as_millis() as u64,
        }))
    }

    /// 打开端到端加密正向转发（`mode = "forward"`）或反向隧道（`mode = "reverse"`）。
    #[allow(clippy::too_many_arguments)]
    pub fn tunnel_open(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        mode: &str,
        local_port: u16,
        remote_host: &str,
        remote_port: u16,
        timeout: Duration,
    ) -> Result<ActiveTunnelRecord, String> {
        let started = Instant::now();
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "tunnel_open")?;

        let peer = self.get_or_connect_os(target)?;
        let tun_num = self.next_tun_id.fetch_add(1, Ordering::Relaxed);
        let tunnel_id = format!("tun-{tun_num}");

        let record = if mode.eq_ignore_ascii_case("reverse") {
            let local_target = LoopbackAddr::new(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                local_port,
            ))?;
            let spec = peer.open_reverse(remote_port, local_target, timeout)?;
            ActiveTunnelRecord {
                tunnel_id: tunnel_id.clone(),
                device: target.to_owned(),
                mode: "reverse".to_owned(),
                local_addr: spec.local_target.to_string(),
                remote_target: format!("127.0.0.1:{}", spec.remote_port),
                internal_id: spec.bind_id,
            }
        } else {
            let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), local_port);
            let spec = peer.open_forward(bind, remote_host, remote_port)?;
            ActiveTunnelRecord {
                tunnel_id: tunnel_id.clone(),
                device: target.to_owned(),
                mode: "forward".to_owned(),
                local_addr: spec.local_addr.to_string(),
                remote_target: format!("{}:{}", spec.remote_host, spec.remote_port),
                internal_id: spec.id,
            }
        };

        if let Ok(mut g) = self.tunnels.lock() {
            g.insert(tunnel_id, record.clone());
        }
        self.leases.record_audit(
            actor,
            kind,
            target,
            "tunnel_open",
            true,
            started.elapsed().as_millis() as u64,
            format!("{} {} <-> {}", record.mode, record.local_addr, record.remote_target),
        );
        Ok(record)
    }

    /// 列出全部活跃加密隧道。
    pub fn list_tunnels(&self) -> Vec<ActiveTunnelRecord> {
        self.tunnels
            .lock()
            .map(|g| g.values().cloned().collect())
            .unwrap_or_default()
    }

    /// 关闭指定编号的加密隧道。
    pub fn tunnel_close(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        tunnel_id: &str,
    ) -> Result<bool, String> {
        let rec = self
            .tunnels
            .lock()
            .ok()
            .and_then(|mut g| g.remove(tunnel_id));
        let Some(rec) = rec else {
            return Ok(false);
        };
        self.leases
            .authorize(lease_id, kind, &rec.device, "tunnel_close")?;
        if let Ok(g) = self.os_peers.lock()
            && let Some(peer) = g.get(&rec.device.to_ascii_lowercase())
        {
            if rec.mode == "reverse" {
                peer.tunnel.close_reverse(rec.internal_id);
            } else {
                peer.tunnel.close_forward(rec.internal_id);
            }
        }
        self.leases
            .record_audit(actor, kind, &rec.device, "tunnel_close", true, 0, tunnel_id);
        Ok(true)
    }

    /// 通过加密隧道打通并探测远端浏览器 Chrome / Edge / WebView DevTools（CDP）。
    #[allow(clippy::too_many_arguments)]
    pub fn browser_cdp(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        remote_port: u16,
        local_port: u16,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases
            .authorize(lease_id, kind, target, "browser_cdp")?;

        let (tunnel_id, probe_port) = if Self::is_local_alias(target) {
            (None, remote_port)
        } else {
            let rec = self.tunnel_open(
                actor,
                kind,
                lease_id,
                target,
                "forward",
                local_port,
                "127.0.0.1",
                remote_port,
                timeout,
            )?;
            let port = rec
                .local_addr
                .parse::<SocketAddr>()
                .map(|a| a.port())
                .unwrap_or(local_port);
            (Some(rec.tunnel_id), port)
        };

        let probe: CdpProbeResult = probe_cdp(probe_port, timeout)?;
        Ok(serde_json::json!({
            "device": target,
            "tunnel_id": tunnel_id,
            "local_port": probe.local_port,
            "browser": probe.browser,
            "protocol_version": probe.protocol_version,
            "browser_ws_url": probe.browser_ws_url,
            "targets": probe.targets,
        }))
    }

    /// 拉取设备诊断日志（裸机读取 UART 输出，OS 设备按系统自动抓取最近日志）。
    #[allow(clippy::too_many_arguments)]
    pub fn log_tail(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        device: &str,
        lines: u32,
        filter: Option<&str>,
        timeout: Duration,
    ) -> Result<serde_json::Value, String> {
        let resolved = self.resolve_alias(device);
        let target = resolved.first().map(String::as_str).unwrap_or(device);
        self.leases.authorize(lease_id, kind, target, "log_tail")?;

        if self.find_bare(target).is_some() {
            return self.bare_serial(actor, kind, lease_id, target, "", None, timeout);
        }
        let n = lines.clamp(10, 500);
        let cmd = if Self::is_local_alias(target) {
            default_log_command(rf_platform::Os::current().id(), n, filter)
        } else {
            let info = self.fleet_info(actor, kind, lease_id, target, timeout)?;
            let os = info.get("os").and_then(|v| v.as_str()).unwrap_or("linux");
            default_log_command(os, n, filter)
        };
        let res = self.exec_single(target, &cmd, timeout);
        Ok(serde_json::json!({
            "device": target,
            "ok": res.ok,
            "lines": n,
            "output": res.stdout,
            "error": res.error,
        }))
    }

    /// 加载并物化声明式多设备工作台（`fabric.toml` / JSON）：挂载裸机、打通隧道并可选执行步骤。
    pub fn apply_fabric(
        &self,
        actor: &str,
        kind: ActorKind,
        lease_id: Option<&str>,
        spec: FabricSpec,
        run_steps: bool,
    ) -> Result<serde_json::Value, String> {
        self.leases
            .authorize(lease_id, kind, &spec.name, "fabric_apply")?;
        if let Ok(mut g) = self.active_fabric.lock() {
            *g = Some(spec.clone());
        }

        let mut bare_results = Vec::new();
        for b in &spec.bare {
            let r = self.bare_attach(
                actor,
                kind,
                lease_id,
                &b.alias,
                &b.transport,
                b.expected_fp.as_deref(),
            );
            bare_results.push(match r {
                Ok(v) => serde_json::json!({"alias": b.alias, "ok": true, "info": v}),
                Err(e) => serde_json::json!({"alias": b.alias, "ok": false, "error": e}),
            });
        }

        let mut tunnel_results = Vec::new();
        for t in &spec.tunnels {
            let r = self.tunnel_open(
                actor,
                kind,
                lease_id,
                &t.device,
                &t.mode,
                t.local_port,
                &t.remote_host,
                t.remote_port,
                DEFAULT_TIMEOUT,
            );
            tunnel_results.push(match r {
                Ok(rec) => serde_json::json!({"name": t.name, "ok": true, "tunnel": rec}),
                Err(e) => serde_json::json!({"name": t.name, "ok": false, "error": e}),
            });
        }

        let mut step_results = Vec::new();
        if run_steps {
            for step in &spec.steps {
                let dur = Duration::from_millis(step.timeout_ms.max(500));
                let res = match step.action.as_str() {
                    "exec" => self
                        .fleet_exec(
                            actor,
                            kind,
                            lease_id,
                            std::slice::from_ref(&step.target),
                            &step.arg,
                            dur,
                        )
                        .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
                    "bare_serial" => self.bare_serial(
                        actor,
                        kind,
                        lease_id,
                        &step.target,
                        &step.arg,
                        step.expect.as_deref(),
                        dur,
                    ),
                    "bare_monitor" => self
                        .fleet_exec(
                            actor,
                            kind,
                            lease_id,
                            std::slice::from_ref(&step.target),
                            &step.arg,
                            dur,
                        )
                        .and_then(|v| serde_json::to_value(v).map_err(|e| e.to_string())),
                    "bare_gpio" => {
                        let (pin, high) = parse_gpio_step_arg(&step.arg)?;
                        self.bare_gpio(actor, kind, lease_id, &step.target, pin, high, dur)
                    }
                    "cdp_probe" => {
                        let port = step.arg.trim().parse::<u16>().unwrap_or(9222);
                        self.browser_cdp(actor, kind, lease_id, &step.target, port, 0, dur)
                    }
                    other => Err(format!("不支持的 fabric 步骤动作：{other}")),
                };
                step_results.push(match res {
                    Ok(v) => serde_json::json!({"step": step.name, "ok": true, "result": v}),
                    Err(e) => serde_json::json!({"step": step.name, "ok": false, "error": e}),
                });
            }
        }

        Ok(serde_json::json!({
            "fabric": spec.name,
            "description": spec.description,
            "roles": spec.roles,
            "groups": spec.groups,
            "bare": bare_results,
            "tunnels": tunnel_results,
            "steps": step_results,
        }))
    }

    /// 优雅关闭池内全部连接与隧道。
    pub fn shutdown(&self) {
        if let Ok(mut g) = self.os_peers.lock() {
            for (_, p) in g.drain() {
                p.close();
            }
        }
        if let Ok(mut g) = self.tunnels.lock() {
            g.clear();
        }
    }
}

impl Drop for FleetPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn configure_serial_port(path: &str, baud: &str) {
    #[cfg(target_os = "macos")]
    {
        let _ = Command::new("stty")
            .args(["-f", path, baud, "raw", "-echo"])
            .status();
    }
    #[cfg(target_os = "linux")]
    {
        let _ = Command::new("stty")
            .args(["-F", path, baud, "raw", "-echo"])
            .status();
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (path, baud);
    }
}

fn exec_local_shell(label: &str, command: &str) -> ExecResult {
    let started = Instant::now();
    let out = if cfg!(target_os = "windows") {
        Command::new("cmd").args(["/C", command]).output()
    } else {
        Command::new("sh").args(["-c", command]).output()
    };
    match out {
        Ok(o) => {
            let mut combined = String::from_utf8_lossy(&o.stdout).into_owned();
            if !o.stderr.is_empty() {
                combined.push_str(&String::from_utf8_lossy(&o.stderr));
            }
            let code = o.status.code().unwrap_or(-1);
            ExecResult {
                device: label.to_owned(),
                ok: o.status.success(),
                exit_code: code,
                stdout: combined,
                duration_ms: started.elapsed().as_millis() as u64,
                error: None,
            }
        }
        Err(e) => ExecResult {
            device: label.to_owned(),
            ok: false,
            exit_code: -1,
            stdout: String::new(),
            duration_ms: started.elapsed().as_millis() as u64,
            error: Some(format!("执行本机命令失败：{e}")),
        },
    }
}

fn default_log_command(os: &str, lines: u32, filter: Option<&str>) -> String {
    let safe_filter = filter
        .map(|s| s.replace(['\'', '"', ';', '`', '$'], ""))
        .filter(|s| !s.is_empty());
    match os {
        "windows" => format!(
            "powershell -NoProfile -Command \"Get-EventLog -LogName Application -Newest {lines} | Format-Table -AutoSize\""
        ),
        "macos" => match safe_filter {
            Some(f) => format!("log show --last 2m --style compact | grep -i '{f}' | tail -n {lines}"),
            None => format!("log show --last 1m --style compact | tail -n {lines}"),
        },
        "android" => match safe_filter {
            Some(f) => format!("logcat -d -t {lines} | grep -i '{f}'"),
            None => format!("logcat -d -t {lines}"),
        },
        _ => match safe_filter {
            Some(f) => format!("journalctl -n {lines} --no-pager 2>/dev/null | grep -i '{f}' || tail -n {lines} /var/log/syslog 2>/dev/null"),
            None => format!("journalctl -n {lines} --no-pager 2>/dev/null || tail -n {lines} /var/log/syslog 2>/dev/null"),
        },
    }
}

fn probe_device(dev: &DeviceRecord, local_v4: &[Ipv4Addr]) -> bool {
    let Ok(fp) = Fingerprint::parse(&dev.fingerprint) else {
        return false;
    };
    let port = dev
        .services
        .get("desktop")
        .or_else(|| dev.services.get("kvm"))
        .copied()
        .unwrap_or(DEFAULT_DESKTOP_PORT);
    for raw in rf_personal::sort_peer_addrs_with_local(&dev.addrs, local_v4) {
        let Ok(ip) = raw.parse::<IpAddr>() else {
            continue;
        };
        if ip.is_loopback() || ip.is_unspecified() {
            continue;
        }
        if let IpAddr::V4(v4) = ip
            && local_v4.contains(&v4)
        {
            continue;
        }
        if rf_link::probe_peer(SocketAddr::new(ip, port), fp, Duration::from_millis(600)) {
            return true;
        }
    }
    false
}

fn parse_gpio_step_arg(arg: &str) -> Result<(u16, Option<bool>), String> {
    let mut pin = None;
    let mut high = None;
    for part in arg.split([',', ' ']).filter(|s| !s.is_empty()) {
        if let Some((k, v)) = part.split_once('=') {
            match k.trim() {
                "pin" => pin = v.trim().parse::<u16>().ok(),
                "high" | "value" => {
                    high = Some(matches!(v.trim(), "1" | "true" | "high" | "on"));
                }
                _ => {}
            }
        } else if pin.is_none() {
            pin = part.parse::<u16>().ok();
        }
    }
    let pin = pin.ok_or_else(|| format!("无效的 bare_gpio 参数：{arg}（示例：pin=4,high=true）"))?;
    Ok((pin, high))
}

fn decode_hex_bytes(hex: &str) -> Result<Vec<u8>, String> {
    let clean: String = hex.chars().filter(|c| !c.is_whitespace() && *c != ':' && *c != '-').collect();
    if !clean.len().is_multiple_of(2) {
        return Err("十六进制字节长度必须为偶数".to_owned());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for chunk in clean.as_bytes().chunks(2) {
        let s = std::str::from_utf8(chunk).map_err(|_| "无效十六进制".to_owned())?;
        let b = u8::from_str_radix(s, 16).map_err(|_| format!("无效十六进制字节：{s}"))?;
        out.push(b);
    }
    Ok(out)
}

fn parse_key_combo(combo: &str) -> Result<Vec<HidUsage>, String> {
    let mut out = Vec::new();
    for raw in combo.split('+').map(str::trim).filter(|s| !s.is_empty()) {
        let usage = match raw.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "lctrl" => HidUsage::LEFT_CTRL,
            "shift" | "lshift" => HidUsage::LEFT_SHIFT,
            "alt" | "option" | "lalt" => HidUsage::LEFT_ALT,
            "cmd" | "meta" | "win" | "super" | "gui" => HidUsage::LEFT_GUI,
            "enter" | "return" => HidUsage::ENTER,
            "esc" | "escape" => HidUsage::ESCAPE,
            "tab" => HidUsage::TAB,
            "space" => HidUsage::SPACE,
            "backspace" | "bs" => HidUsage::BACKSPACE,
            "delete" | "del" => HidUsage::new(0x4C).map_err(|_| "bad hid".to_owned())?,
            "up" => HidUsage::new(0x52).map_err(|_| "bad hid".to_owned())?,
            "down" => HidUsage::new(0x51).map_err(|_| "bad hid".to_owned())?,
            "left" => HidUsage::new(0x50).map_err(|_| "bad hid".to_owned())?,
            "right" => HidUsage::new(0x4F).map_err(|_| "bad hid".to_owned())?,
            "home" => HidUsage::new(0x4A).map_err(|_| "bad hid".to_owned())?,
            "end" => HidUsage::new(0x4D).map_err(|_| "bad hid".to_owned())?,
            "pageup" | "pgup" => HidUsage::new(0x4B).map_err(|_| "bad hid".to_owned())?,
            "pagedown" | "pgdn" => HidUsage::new(0x4E).map_err(|_| "bad hid".to_owned())?,
            s if s.len() == 1 => {
                let ch = s.chars().next().unwrap_or('a');
                ascii_to_hid(ch)
                    .map(|(_, u)| u)
                    .ok_or_else(|| format!("不支持的键名：{raw}"))?
            }
            other => return Err(format!("无法识别的键名：{other}")),
        };
        out.push(usage);
    }
    if out.is_empty() {
        return Err("组合键不能为空".to_owned());
    }
    Ok(out)
}

fn ascii_to_hid(ch: char) -> Option<(bool, HidUsage)> {
    let (shift, code) = match ch {
        'a'..='z' => (false, 0x04 + (ch as u16 - 'a' as u16)),
        'A'..='Z' => (true, 0x04 + (ch as u16 - 'A' as u16)),
        '1'..='9' => (false, 0x1E + (ch as u16 - '1' as u16)),
        '0' => (false, 0x27),
        '\n' | '\r' => (false, 0x28),
        '\t' => (false, 0x2B),
        ' ' => (false, 0x2C),
        '-' => (false, 0x2D),
        '_' => (true, 0x2D),
        '=' => (false, 0x2E),
        '+' => (true, 0x2E),
        '.' => (false, 0x37),
        ',' => (false, 0x36),
        '/' => (false, 0x38),
        ':' => (true, 0x33),
        ';' => (false, 0x33),
        _ => return None,
    };
    HidUsage::new(code).ok().map(|u| (shift, u))
}

/// 在本地独立端口运行一个纯 `rf-bare` TCP 虚拟裸机服务端（供端到端集成测试与 `rustflows bridge` 使用）。
pub fn spawn_virtual_bare_tcp_server(
    name: String,
    bind: SocketAddr,
    pinned_client: Option<BareFingerprint>,
) -> Result<(SocketAddr, BareFingerprint, Arc<AtomicBool>), String> {
    let listener = TcpListener::bind(bind).map_err(|e| format!("无法绑定 {bind}：{e}"))?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let mut seed = [0u8; 32];
    let mut h = Sha256::new();
    h.update(b"rf-bare-tcp-virtual-v1:");
    h.update(name.as_bytes());
    h.update(addr.port().to_le_bytes());
    seed.copy_from_slice(&h.finalize());
    let fp = BareKeypair::from_secret_bytes(seed).fingerprint();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let _ = thread::Builder::new()
        .name(format!("rf-bare-tcp-{}", addr.port()))
        .spawn(move || {
            let _ = listener.set_nonblocking(true);
            while !flag.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nodelay(true);
                        let _ = stream.set_nonblocking(true);
                        let mut node: BareNode<1024> = BareNode::new(
                            BareKeypair::from_secret_bytes(seed),
                            pinned_client,
                            BareCaps(u64::MAX),
                        );
                        let mut hal = VirtualBareHal::new(&name);
                        let mut ent = 1u8;
                        struct TcpBareTr<'a>(&'a mut TcpStream);
                        impl rf_bare::BareTransport for TcpBareTr<'_> {
                            fn poll_rx(&mut self, buf: &mut [u8]) -> usize {
                                self.0.read(buf).unwrap_or(0)
                            }
                            fn poll_tx(&mut self, data: &[u8]) -> usize {
                                self.0.write(data).unwrap_or(0)
                            }
                        }
                        while !flag.load(Ordering::Acquire) {
                            let mut tr = TcpBareTr(&mut stream);
                            let c = ent;
                            ent = ent.wrapping_add(1);
                            let ev = node.poll(&mut tr, &mut hal, |e| e.fill(c ^ 0x3C));
                            if matches!(ev, NodeEvent::Idle) {
                                thread::sleep(Duration::from_millis(2));
                            }
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
    Ok((addr, fp, stop))
}
