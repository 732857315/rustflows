//! 控制端观看：解码对方的画面到共享的 [`VideoSurface`]，把画面上的输入转成对方显示器上的
//! 绝对指针、按钮、滚轮和按键。
//!
//! - 只有对方授予键鼠时才发送输入；只授予画面时为纯观看；
//! - 画面失去焦点或断开时释放所有按住的键和按钮（rf-core 会话账本另有兜底）。

use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rf_codec::rft3::{MAGIC_V3, Rft3Decoder};
use rf_codec::tiles::TileDecoder;
use rf_core::{ControllerOutput, ControllerSession};
use rf_input::{DisplayId, HidUsage, InputEvent, MouseButton};
use rf_link::{ChannelKind, Link, LinkEvent, PathKind};
use rf_platform::{AudioVolume, PlatformBackend, SpatialPanelProps, SystemAction};
use rf_plugin::{VideoAdjust, VideoInput, VideoSurface};
use rf_proto::msg::{CloseReason, control_message::Body as Control};
use rf_proto::{Capability, CapabilitySet};
use rf_session::{
    AudioSink, ClipboardSync, FileBrowserMsg, FileReceiver, KeymapConfig, Outbox, PeerKeys,
    RemoteDirListing, RemoteSettingsMsg, RemoteSettingsPatch, RemoteSettingsSnapshot, Screen,
    SystemCtlMsg, close_text, decode_file_browser, decode_remote_settings, decode_system_ctl,
    encode_audio_set, encode_delete_req, encode_download_req, encode_list_req, encode_mkdir_req,
    encode_remote_settings_get, encode_remote_settings_update, encode_rename_req,
    encode_set_upload_dir, encode_system_ctl, is_clipboard_message, is_file_ack,
    is_file_browser_message, is_remote_settings_message, is_system_ctl_message, wire,
};

use crate::stream::{
    CAP_H264, CAP_TILES, CAP_TILES_V2, CAP_TILES_V3, DecoderFactory, QualityMode,
    decode_capture_error, decode_h264, decode_pong, decode_privacy_state,
    decode_sleep_on_disconnect_state, encode_caps, encode_focus_hint, encode_keyframe_request,
    encode_ping, encode_privacy_set, encode_quality, encode_rtt_report, encode_select,
    encode_sleep_on_disconnect_set, encode_stream_config, encode_tile_ack, encode_tile_miss,
};
use rf_platform::VideoDecoder;

/// 远程桌面窗口指针移动最小发送间隔（8ms ≈ 125Hz，避免 1000Hz 鼠标产生冗余网络包，点击前立即冲刷）。
const DESKTOP_POINTER_COALESCE: Duration = Duration::from_millis(8);
/// 连续 H.264 无输出达到该阈值时触发软件解码/图块回退（无论是否已出过首帧，彻底杜绝首帧后永久冻屏）。
pub(crate) const H264_EMPTY_STALL_LIMIT: u32 = 60;
/// 帧间隔 / 解码耗时滑动窗口样本数（用于真实 P50/P95 遥测）。
const TELEMETRY_WINDOW: usize = 120;
/// 单次 UI tick 最多拉取的网络事件数（控制/输入全部即时处理，视频受解码时间预算约束）。
const MAX_TICK_RECV_EVENTS: usize = 64;
/// H.264 非关键帧积压超过该阈值时丢弃旧队列并立刻请求关键帧，优先恢复实时低延迟。
const MAX_PENDING_H264_PFRAMES: usize = 12;

/// 观看一台设备。
pub(crate) struct Viewer {
    link: Arc<Link>,
    session: ControllerSession,
    start: Instant,
    decoder: TileDecoder,
    rft3: Rft3Decoder,
    h264_factory: Option<DecoderFactory>,
    h264: Option<Box<dyn VideoDecoder>>,
    /// 上次请求关键帧的时间（限制频率）。
    key_requested: Option<Instant>,
    /// 连续 H.264 解码失败或无输出计数（超限时自动先保留实例切软解，再降级 RFT2 智能图块，杜绝永久冻屏）。
    h264_err_streak: u32,
    h264_empty_streak: u32,
    /// 当前是否已升级至软件 H.264 回退（跨关键帧重置保留，不因短暂报错退回已损坏的硬解）。
    h264_force_software: bool,
    /// 待解码视频帧缓冲队列（与控制/输入通道分离，支持超时预算让出与过期帧丢弃）。
    pending_video: VecDeque<(Instant, Vec<u8>)>,
    /// 收到的视频包总数、因积压/新关键帧跳过丢弃的旧帧数、解码器卡死/回退次数。
    pub(crate) recv_video_frames: u64,
    pub(crate) dropped_stale_frames: u64,
    pub(crate) decoder_stalls: u64,
    /// 真实新帧显示间隔（ms）与解码耗时（us）滑动窗口，用于计算 P50 / P95。
    frame_intervals_ms: VecDeque<u32>,
    decode_times_us: VecDeque<u32>,
    last_display_frame_at: Option<Instant>,
    pub(crate) last_queue_age_ms: u32,
    /// 收到的 H.264 帧数。
    pub(crate) h264_frames: u64,
    /// 收到的 RFT2 智能混合帧数。
    pub(crate) rft2_frames: u64,
    /// 收到的 RFT3 差值/缓存/位移帧数及累计短 ID 缓存命中块数。
    pub(crate) rft3_frames: u64,
    pub(crate) rft3_cache_hits: u64,
    last_focus_hint_at: Option<Instant>,
    /// 当前画质模式（智能 / 无损 / 流畅）。
    pub(crate) quality: QualityMode,
    /// 实时往返延迟（毫秒）。
    pub(crate) rtt_ms: Option<u32>,
    last_ping: Option<Instant>,
    pub(crate) surface: VideoSurface,
    pub(crate) displays: Vec<Screen>,
    pub(crate) display: Option<u32>,
    /// 多屏打开同一主机副屏时的目标显示器 ID，待显示器列表到达后自动切换。
    pub(crate) preferred_display: Option<u32>,
    /// 该屏幕独立的 GPU 视觉调校、旋转、缩放与环幕属性。
    pub(crate) adjust: VideoAdjust,
    /// 实时流编码上限（0 表示自动）。
    pub(crate) stream_max_width: u32,
    pub(crate) stream_fps: u32,
    pub(crate) stream_bitrate_mbps: u32,
    /// 若已弹出为 Horizon OS / Android 独立 3D 空间窗口，记录占用的槽位号（0..6）。
    pub(crate) panel_slot: Option<usize>,
    /// 独立 3D 空间窗口异步拉起时刻（宽限期内不因 Activity 尚未完成 onCreate 而提前清空槽位）。
    pub(crate) panel_launch_at: Option<Instant>,
    /// 上次推送到独立 3D 空间窗口的画面序号（仅推帧真实成功时推进，避免失败帧漏重推）。
    pub(crate) panel_pushed_seq: u64,
    /// 独立 3D 空间窗口专用的待推稀疏脏矩形队列（与主窗 GPU 清理解耦，推帧失败不丢区）。
    pub(crate) panel_dirty_rects: Vec<(u32, u32, u32, u32)>,
    /// 是否需要对独立 3D 空间窗口执行整帧推送（首帧、重开、尺寸变化、H.264 或脏区超限时置位）。
    pub(crate) panel_dirty_full: bool,
    pub(crate) active: bool,
    /// 会话是否曾进入激活态（用于区分“已连接后因对端更新重启断开”与“握手未通过即关闭”）。
    pub(crate) ever_active: bool,
    /// 若本会话来自自动重连且尚未激活，记录已尝试次数以便对端仍在重启时继续重试。
    pub(crate) reconnect_attempt: Option<u32>,
    pub(crate) awaiting_consent: bool,
    pub(crate) granted: CapabilitySet,
    pub(crate) closed: Option<String>,
    lost: Option<String>,
    /// 对方系统与快捷键适配。
    keys_for_peer: PeerKeys,
    keymap: KeymapConfig,
    keys: BTreeSet<u16>,
    buttons: u8,
    /// 输入归属跟随会话，不能用会变动的网格下标、显示器号或面板槽位判别。
    pub(crate) input_id: usize,
    held_source: usize,
    pointer_source: usize,
    pub(crate) frames: u64,
    clipboard: Option<ClipboardSync>,
    /// 发给对方的文件。
    pub(crate) outbox: Outbox,
    /// 从对方下载的文件接收器。
    pub(crate) downloads: FileReceiver,
    /// 最近下载完成的文件路径。
    pub(crate) downloaded: Vec<PathBuf>,
    /// 实时帧率统计。
    pub(crate) fps: u32,
    fps_window_start: Instant,
    fps_window_frames: u64,
    /// 本地只读锁（勾选后暂停一切远端键鼠发送，防误触）。
    pub(crate) read_only: bool,
    /// 缩放模式：`true` 适应窗口，`false` 1:1 原始像素比例。
    pub(crate) fit: bool,
    /// 远端文件浏览器是否展开及当前列举结果。
    pub(crate) files_open: bool,
    pub(crate) remote_dir: Option<RemoteDirListing>,
    pub(crate) file_mkdir_draft: String,
    pub(crate) file_rename_from: Option<String>,
    pub(crate) file_rename_draft: String,
    pub(crate) file_op_feedback: Option<(bool, String)>,
    /// 远端系统操作反馈与主音量状态。
    pub(crate) sys_feedback: Option<(bool, String)>,
    pub(crate) peer_volume: Option<AudioVolume>,
    /// 远端设备设置管理面板是否展开、最新快照与修改反馈。
    pub(crate) settings_open: bool,
    pub(crate) remote_settings: Option<RemoteSettingsSnapshot>,
    pub(crate) remote_settings_relay: String,
    pub(crate) remote_settings_feedback: Option<(bool, String)>,
    /// 指针移动去重与 8ms 合批状态。
    last_pointer: Option<(u32, u16, u16)>,
    pending_pointer: Option<InputEvent>,
    last_pointer_at: Option<Instant>,
    /// 被控端是否支持及当前是否开启了「隐私黑屏防窥」。
    pub(crate) peer_privacy_supported: bool,
    pub(crate) peer_privacy_active: bool,
    pub(crate) peer_privacy_pending: Option<(bool, Instant)>,
    pub(crate) privacy_feedback: Option<String>,
    /// 当前会话解除控制后是否自动熄灭被控端屏幕。
    pub(crate) peer_sleep_on_disconnect: bool,
    /// 远端实时音频播放接收器（默认关闭，用户点击工具栏「声音」后开启）。
    pub(crate) audio: AudioSink,
    /// 被控端屏幕采集失败提示（如 macOS 缺少「屏幕录制」权限）。
    pub(crate) capture_error: Option<String>,
}

impl Viewer {
    /// 仅测试使用的兼容构造器（以旧版 `swap_keys` 布尔值初始化统一键位配置）。
    #[cfg(test)]
    pub(crate) fn new(
        link: Arc<Link>,
        h264: Option<DecoderFactory>,
        swap_keys: bool,
        downloads_dir: PathBuf,
    ) -> Self {
        Self::with_keymap(
            link,
            h264,
            KeymapConfig::from_legacy_swap(swap_keys),
            downloads_dir,
        )
    }

    /// 使用完整统一键位配置创建远程桌面观看会话。
    pub(crate) fn with_keymap(
        link: Arc<Link>,
        h264: Option<DecoderFactory>,
        keymap: KeymapConfig,
        downloads_dir: PathBuf,
    ) -> Self {
        static NEXT_INPUT_ID: std::sync::atomic::AtomicUsize =
            std::sync::atomic::AtomicUsize::new(1);
        let input_id = NEXT_INPUT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let session = ControllerSession::new(
            rf_session::controller_config_for(
                link.path_kind(),
                CapabilitySet::EMPTY
                    .with(Capability::View)
                    .with(Capability::Input)
                    .with(Capability::ClipboardIn)
                    .with(Capability::ClipboardOut)
                    .with(Capability::FileIn)
                    .with(Capability::FileOut)
                    .with(Capability::Audio),
            ),
            0,
        );
        let now = Instant::now();
        let mut v = Self {
            link,
            session,
            start: now,
            decoder: TileDecoder::new(),
            rft3: Rft3Decoder::new(),
            h264_factory: h264,
            h264: None,
            key_requested: None,
            h264_err_streak: 0,
            h264_empty_streak: 0,
            h264_force_software: false,
            pending_video: VecDeque::new(),
            recv_video_frames: 0,
            dropped_stale_frames: 0,
            decoder_stalls: 0,
            frame_intervals_ms: VecDeque::with_capacity(TELEMETRY_WINDOW),
            decode_times_us: VecDeque::with_capacity(TELEMETRY_WINDOW),
            last_display_frame_at: None,
            last_queue_age_ms: 0,
            h264_frames: 0,
            rft2_frames: 0,
            rft3_frames: 0,
            rft3_cache_hits: 0,
            last_focus_hint_at: None,
            quality: QualityMode::Smart,
            rtt_ms: None,
            last_ping: None,
            surface: VideoSurface::new(),
            displays: Vec::new(),
            display: None,
            preferred_display: None,
            adjust: VideoAdjust::default(),
            stream_max_width: 0,
            stream_fps: 0,
            stream_bitrate_mbps: 0,
            panel_slot: None,
            panel_launch_at: None,
            panel_pushed_seq: 0,
            panel_dirty_rects: Vec::new(),
            panel_dirty_full: true,
            active: false,
            ever_active: false,
            reconnect_attempt: None,
            awaiting_consent: false,
            granted: CapabilitySet::EMPTY,
            closed: None,
            lost: None,
            keys_for_peer: PeerKeys::default(),
            keymap,
            keys: BTreeSet::new(),
            buttons: 0,
            input_id,
            held_source: input_id,
            pointer_source: input_id,
            frames: 0,
            clipboard: None,
            outbox: Outbox::default(),
            downloads: FileReceiver::new(downloads_dir),
            downloaded: Vec::new(),
            fps: 0,
            fps_window_start: now,
            fps_window_frames: 0,
            read_only: false,
            fit: true,
            files_open: false,
            remote_dir: None,
            file_mkdir_draft: String::new(),
            file_rename_from: None,
            file_rename_draft: String::new(),
            file_op_feedback: None,
            sys_feedback: None,
            peer_volume: None,
            settings_open: false,
            remote_settings: None,
            remote_settings_relay: String::new(),
            remote_settings_feedback: None,
            last_pointer: None,
            pending_pointer: None,
            last_pointer_at: None,
            peer_privacy_supported: false,
            peer_privacy_active: false,
            peer_privacy_pending: None,
            privacy_feedback: None,
            peer_sleep_on_disconnect: false,
            audio: AudioSink::new(),
            capture_error: None,
        };
        v.pump();
        v
    }

    pub(crate) fn link(&self) -> &Link {
        &self.link
    }

    pub(crate) fn peer_os(&self) -> Option<rf_platform::Os> {
        self.keys_for_peer.peer
    }

    fn now(&self) -> u64 {
        self.start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
    }

    fn pump(&mut self) {
        while let Some(out) = self.session.poll_output() {
            match out {
                ControllerOutput::SendControl(m) => wire::send_control(&self.link, &m),
                ControllerOutput::SendInput(m) => wire::send_input(&self.link, &m),
                ControllerOutput::AwaitingConsent => self.awaiting_consent = true,
                ControllerOutput::Activated {
                    granted,
                    negotiated,
                } => {
                    self.keys_for_peer =
                        PeerKeys::with_config(&negotiated.peer_platform, self.keymap);
                    self.awaiting_consent = false;
                    self.granted = granted;
                    self.active = granted.contains(Capability::View);
                    if self.active {
                        self.ever_active = true;
                        self.reconnect_attempt = None;
                        // 告诉对方本机能解码的格式（兼容 RFT1/RFT2，优先启用 RFT3 差值+缓存+位移，支持按需 H.264 混合）。
                        let caps = if self.h264_factory.is_some() {
                            CAP_TILES | CAP_TILES_V2 | CAP_TILES_V3 | CAP_H264
                        } else {
                            CAP_TILES | CAP_TILES_V2 | CAP_TILES_V3
                        };
                        let _ = self.link.send(ChannelKind::Data, encode_caps(caps));
                        let _ = self
                            .link
                            .send(ChannelKind::Data, encode_quality(self.quality));
                        if self.stream_max_width > 0
                            || self.stream_fps > 0
                            || self.stream_bitrate_mbps > 0
                        {
                            self.apply_stream_config();
                        }
                        self.send_ping();
                    } else {
                        self.closed = Some("对方没有允许查看屏幕".to_owned());
                    }
                }
                ControllerOutput::InputReset { .. } => {
                    self.keys.clear();
                    self.buttons = 0;
                }
                ControllerOutput::Closed { reason } => {
                    self.active = false;
                    self.awaiting_consent = false;
                    self.audio.set_enabled(false);
                    self.release_video_memory();
                    self.closed = Some(match &self.lost {
                        Some(d) if reason == CloseReason::TransportLost => format!("连接中断：{d}"),
                        _ => close_text(reason),
                    });
                }
            }
        }
    }

    /// 处理连接上的事件。
    pub(crate) fn on_link(&mut self, event: LinkEvent, platform: &dyn PlatformBackend) {
        let now = self.now();
        match event {
            LinkEvent::Frame {
                kind: ChannelKind::Control,
                payload,
            } => {
                if let Some(msg) = wire::decode_control(&payload) {
                    let close = matches!(msg.body, Some(Control::Close(_)));
                    self.session.handle_control(now, msg);
                    if close {
                        self.release_all();
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Video,
                payload,
            } => {
                if !self.active {
                } else if let Some((w, h, _, annex_b)) = decode_h264(&payload) {
                    self.on_h264(w, h, annex_b);
                } else if payload.starts_with(MAGIC_V3) {
                    self.on_rft3(&payload);
                } else if self.decoder.apply(&payload).is_ok() {
                    if payload.starts_with(b"RFT2") {
                        self.rft2_frames += 1;
                    }
                    self.present();
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_clipboard_message(&payload) => {
                if self.granted.contains(Capability::ClipboardOut)
                    && let Some(c) = &mut self.clipboard
                {
                    c.apply(platform, &payload);
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_file_ack(&payload) => {
                self.outbox.on_ack(&payload);
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_file_browser_message(&payload) => {
                match decode_file_browser(&payload) {
                    Some(FileBrowserMsg::ListResp(listing)) => {
                        self.remote_dir = Some(listing);
                    }
                    Some(FileBrowserMsg::OpResp { ok, message, .. }) => {
                        self.file_op_feedback = Some((ok, message));
                        if ok
                            && let Some(path) = self.remote_dir.as_ref().map(|d| d.path.clone())
                        {
                            self.request_dir(&path);
                        }
                    }
                    _ => {}
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_system_ctl_message(&payload) => match decode_system_ctl(&payload) {
                Some(SystemCtlMsg::ActionResp { ok, message, .. }) => {
                    self.sys_feedback = Some((ok, message));
                }
                Some(SystemCtlMsg::VolumeResp {
                    ok,
                    volume,
                    message,
                }) => {
                    if ok {
                        self.peer_volume = Some(volume);
                    } else if !message.is_empty() {
                        self.sys_feedback = Some((false, message));
                    }
                }
                _ => {}
            },
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if is_remote_settings_message(&payload) => {
                if let Some(msg) = decode_remote_settings(&payload) {
                    match msg {
                        RemoteSettingsMsg::StateResp(snap) => {
                            self.remote_settings_relay = snap.relay.clone();
                            self.remote_settings = Some(snap);
                        }
                        RemoteSettingsMsg::UpdateResp { ok, message, state } => {
                            if let Some(snap) = state {
                                self.remote_settings_relay = snap.relay.clone();
                                self.remote_settings = Some(snap);
                            }
                            self.remote_settings_feedback = Some((ok, message));
                        }
                        RemoteSettingsMsg::GetReq | RemoteSettingsMsg::UpdateReq(_) => {}
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::File,
                payload,
            } => {
                if let Some(ack) = self.downloads.on_message(&payload) {
                    let _ = self.link.send(ChannelKind::Data, ack);
                }
                self.downloaded.append(&mut self.downloads.saved);
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_pong(&payload).is_some() => {
                if let Some(sent) = decode_pong(&payload) {
                    let rtt = now.saturating_sub(sent).min(u64::from(u32::MAX)) as u32;
                    self.rtt_ms = Some(rtt);
                    // 将实测 RTT 回传给推流端，替代固定写死的 40ms。
                    let _ = self.link.send(ChannelKind::Data, encode_rtt_report(rtt));
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_privacy_state(&payload).is_some() => {
                if let Some((supported, active)) = decode_privacy_state(&payload) {
                    let prev_active = self.peer_privacy_active;
                    self.peer_privacy_supported = supported;
                    self.peer_privacy_active = active;
                    if let Some((want, _)) = self.peer_privacy_pending.take() {
                        if active == want {
                            self.privacy_feedback = Some(if active {
                                "已开启远端隐私黑屏防窥（物理屏幕变黑并隐藏光标、屏蔽旁人键鼠）"
                                    .to_owned()
                            } else {
                                "已解除远端隐私黑屏".to_owned()
                            });
                        } else if !supported {
                            self.privacy_feedback =
                                Some("对方设备暂不支持隐私黑屏防窥".to_owned());
                        } else {
                            self.privacy_feedback = Some(if want {
                                "开启远端隐私黑屏失败，请重试或检查对方系统权限".to_owned()
                            } else {
                                "解除远端隐私黑屏失败，请重试".to_owned()
                            });
                        }
                    } else if prev_active && !active {
                        self.privacy_feedback = Some("远端隐私黑屏已解除".to_owned());
                    }
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_sleep_on_disconnect_state(&payload).is_some() => {
                if let Some(enabled) = decode_sleep_on_disconnect_state(&payload) {
                    self.peer_sleep_on_disconnect = enabled;
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } if decode_capture_error(&payload).is_some() => {
                if let Some(err) = decode_capture_error(&payload) {
                    self.capture_error = (!err.is_empty()).then_some(err);
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Data,
                payload,
            } => {
                if let Some(screens) = wire::decode_displays(&payload) {
                    if let Some(pref) = self.preferred_display
                        && screens.iter().any(|s| s.id == pref)
                    {
                        self.preferred_display = None;
                        self.display = Some(pref);
                        let _ = self.link.send(ChannelKind::Data, encode_select(pref));
                    } else if self
                        .display
                        .is_none_or(|d| !screens.iter().any(|s| s.id == d))
                    {
                        self.display = screens
                            .iter()
                            .find(|s| s.primary)
                            .or_else(|| screens.first())
                            .map(|s| s.id);
                    }
                    self.displays = screens;
                }
            }
            LinkEvent::Frame {
                kind: ChannelKind::Audio,
                payload,
            } => {
                if self.active && self.granted.contains(Capability::Audio) {
                    self.audio.on_frame(platform, &payload);
                }
            }
            LinkEvent::Frame { .. } => {}
            LinkEvent::Closed(reason) => {
                self.lost = Some(reason);
                self.session.transport_lost();
            }
        }
        self.pump();
    }

    /// 立即向被控端请求新的关键帧（用于独立面板重开、软解回退或队列丢帧后的即时画面恢复）。
    pub(crate) fn request_keyframe_now(&mut self) {
        self.key_requested = Some(Instant::now());
        let _ = self.link.send(ChannelKind::Data, encode_keyframe_request());
    }

    /// 优先处理输入与控制消息，再在严格时间预算内解码最新视频帧，避免 40ms 同步批量解码饿死输入与渲染。
    /// 返回 `true` 表示队列中仍有未处理事件，调用方应尽快再次唤醒。
    pub(crate) fn drain_link_prioritized(
        &mut self,
        platform: &dyn PlatformBackend,
        decode_budget: Duration,
    ) -> bool {
        // 输入最高优先级：先冲刷待发指针，再读网络包。
        self.flush_pending_pointer();

        let mut received = 0usize;
        let mut hit_recv_cap = false;
        while let Some(event) = self.link.try_recv() {
            received += 1;
            match event {
                LinkEvent::Frame {
                    kind: ChannelKind::Video,
                    payload,
                } => {
                    self.recv_video_frames = self.recv_video_frames.saturating_add(1);
                    if self.active {
                        self.pending_video.push_back((Instant::now(), payload));
                    }
                }
                other => {
                    self.on_link(other, platform);
                }
            }
            if received >= MAX_TICK_RECV_EVENTS {
                hit_recv_cap = true;
                break;
            }
        }

        // 若队列中已到达更新的 H.264 IDR 关键帧，直接跳过其前面的旧视频包避免解旧帧拖垮实时性。
        if self.pending_video.len() > 1 {
            if let Some(last_idr_idx) = self
                .pending_video
                .iter()
                .rposition(|(_, p)| decode_h264(p).is_some_and(|(_, _, key, _)| key))
                && last_idr_idx > 0
            {
                self.pending_video.drain(..last_idr_idx);
                self.dropped_stale_frames = self
                    .dropped_stale_frames
                    .saturating_add(last_idr_idx as u64);
            } else if self.pending_video.len() > MAX_PENDING_H264_PFRAMES
                && self
                    .pending_video
                    .iter()
                    .all(|(_, p)| decode_h264(p).is_some())
            {
                let dropped = self.pending_video.len() as u64;
                self.pending_video.clear();
                self.dropped_stale_frames = self.dropped_stale_frames.saturating_add(dropped);
                if let Some(dec) = &mut self.h264 {
                    dec.reset_for_keyframe();
                }
                self.request_keyframe_now();
            }
        }

        let decode_started = Instant::now();
        let mut decoded_count = 0usize;
        while let Some((enqueued_at, payload)) = self.pending_video.pop_front() {
            let queue_age = enqueued_at.elapsed().as_millis().min(u128::from(u32::MAX)) as u32;
            let frame_start = Instant::now();
            let before_frames = self.frames;
            if let Some((w, h, _, annex_b)) = decode_h264(&payload) {
                self.on_h264(w, h, annex_b);
            } else if payload.starts_with(MAGIC_V3) {
                self.on_rft3(&payload);
            } else if self.decoder.apply(&payload).is_ok() {
                if payload.starts_with(b"RFT2") {
                    self.rft2_frames += 1;
                }
                self.present();
            }
            if self.frames > before_frames {
                self.record_display_timing(frame_start.elapsed(), queue_age);
            }
            decoded_count += 1;
            // 至少推进 1 帧避免饿死，超过严格时间预算立即交还 UI 主线程处理触摸/绘制。
            if decoded_count >= 1 && decode_started.elapsed() >= decode_budget {
                break;
            }
        }

        !self.pending_video.is_empty() || hit_recv_cap
    }

    fn record_display_timing(&mut self, decode_dur: Duration, queue_age_ms: u32) {
        let now = Instant::now();
        self.last_queue_age_ms = queue_age_ms;
        if let Some(prev) = self.last_display_frame_at {
            let interval_ms = now
                .saturating_duration_since(prev)
                .as_millis()
                .min(u128::from(u32::MAX)) as u32;
            if self.frame_intervals_ms.len() >= TELEMETRY_WINDOW {
                self.frame_intervals_ms.pop_front();
            }
            self.frame_intervals_ms.push_back(interval_ms);
        }
        self.last_display_frame_at = Some(now);
        let us = decode_dur.as_micros().min(u128::from(u32::MAX)) as u32;
        if self.decode_times_us.len() >= TELEMETRY_WINDOW {
            self.decode_times_us.pop_front();
        }
        self.decode_times_us.push_back(us);
    }

    pub(crate) fn frame_interval_percentile_ms(&self, pct: usize) -> Option<u32> {
        percentile_u32(&self.frame_intervals_ms, pct)
    }

    pub(crate) fn decode_time_percentile_us(&self, pct: usize) -> Option<u32> {
        percentile_u32(&self.decode_times_us, pct)
    }

    pub(crate) fn active_codec_label(&self) -> &'static str {
        if let Some(dec) = &self.h264 {
            if dec.is_software() || self.h264_force_software {
                "H.264 软件"
            } else {
                "H.264 硬件"
            }
        } else if self.rft3_frames > 0 {
            "RFT3 智能图块"
        } else if self.rft2_frames > 0 {
            "RFT2 图块"
        } else if self.frames > 0 {
            "RFT1 图块"
        } else {
            "等待首帧"
        }
    }

    pub(crate) fn route_label(&self) -> &'static str {
        match self.link.path_kind() {
            PathKind::Direct => "直连",
            PathKind::P2p => "P2P",
            PathKind::Relay => "中继",
            PathKind::Git => "Git 兜底",
        }
    }

    pub(crate) fn negotiated_fps(&self) -> u32 {
        if self.stream_fps > 0 {
            self.stream_fps
        } else if self.link.path_kind() == PathKind::Git {
            4
        } else {
            60
        }
    }

    pub(crate) fn telemetry_summary(
        &self,
        spatial_panels: usize,
    ) -> rf_plugin::StreamTelemetrySummary {
        let (width, height) = {
            let b = self.surface.lock();
            (b.width, b.height)
        };
        rf_plugin::StreamTelemetrySummary {
            route: self.route_label(),
            codec: self.active_codec_label(),
            negotiated_fps: self.negotiated_fps(),
            actual_fps: self.fps,
            rtt_ms: self.rtt_ms,
            frame_interval_p50_ms: self.frame_interval_percentile_ms(50),
            frame_interval_p95_ms: self.frame_interval_percentile_ms(95),
            spatial_panels,
            width,
            height,
        }
    }

    /// H.264 画面：解码后整幅更新共享画面。兼容解码器宏块对齐裁剪，连续无输出（含首帧之后）或失败时
    /// 优先原地保留并切换软件 H.264，彻底失败时才退回 RFT2 智能图块，杜绝首帧后永久冻屏与软件回退丢失。
    pub(crate) fn on_h264(&mut self, width: u32, height: u32, annex_b: &[u8]) {
        self.capture_error = None;
        if self.h264.is_none() {
            match self.h264_factory.as_ref().map(|make| make()) {
                Some(Ok(mut d)) => {
                    if self.h264_force_software {
                        let _ = d.prefer_software();
                    }
                    self.h264 = Some(d);
                }
                _ => {
                    self.fallback_to_tiles();
                    return;
                }
            }
        }
        let Some(dec) = &mut self.h264 else {
            return;
        };
        match dec.decode(annex_b) {
            Ok(Some(frame)) if frame.width > 0 && frame.height > 0 => {
                let row_bytes = frame.stride.max(frame.width as usize * 4);
                let needed = row_bytes.saturating_mul(frame.height as usize);
                if frame.data.len() < needed {
                    return;
                }
                if dec.is_software() {
                    self.h264_force_software = true;
                }
                self.h264_err_streak = 0;
                self.h264_empty_streak = 0;
                self.h264_frames += 1;
                // 若硬件解码器保留了 H.264 16/32 像素宏块填充（例如 1920x1080 输出 1920x1088），
                // 自动裁剪到包头声明的目标宽高，绝不静默丢帧导致黑屏。
                let (out_w, out_h, pixels) =
                    if (frame.width, frame.height) == (width, height)
                        && row_bytes == width as usize * 4
                    {
                        (width, height, frame.data)
                    } else {
                        let tw = if width > 0
                            && frame.width >= width
                            && frame.width - width <= 32
                        {
                            width
                        } else {
                            frame.width
                        };
                        let th = if height > 0
                            && frame.height >= height
                            && frame.height - height <= 32
                        {
                            height
                        } else {
                            frame.height
                        };
                        let dst_row = tw as usize * 4;
                        let mut cropped = vec![0u8; dst_row * th as usize];
                        for y in 0..th as usize {
                            let s0 = y * row_bytes;
                            let d0 = y * dst_row;
                            cropped[d0..d0 + dst_row].copy_from_slice(&frame.data[s0..s0 + dst_row]);
                        }
                        (tw, th, cropped)
                    };
                let mut buf = self.surface.lock();
                buf.width = out_w;
                buf.height = out_h;
                buf.pixels = pixels;
                buf.dirty = None;
                buf.dirty_rects.clear();
                buf.seq += 1;
                drop(buf);
                self.panel_dirty_full = true;
                self.panel_dirty_rects.clear();
                self.frames += 1;
            }
            Ok(_) => {
                // 无论是否已出过首帧，都持续统计连续无输出，彻底消除首帧后永久冻屏。
                self.h264_empty_streak = self.h264_empty_streak.saturating_add(1);
                if self.h264_empty_streak == 15 || self.h264_empty_streak == 35 {
                    self.request_keyframe_now();
                } else if self.h264_empty_streak >= H264_EMPTY_STALL_LIMIT {
                    self.decoder_stalls = self.decoder_stalls.saturating_add(1);
                    self.h264_empty_streak = 0;
                    let switched_to_sw = self
                        .h264
                        .as_mut()
                        .is_some_and(|d| !self.h264_force_software && d.prefer_software());
                    if switched_to_sw {
                        self.h264_force_software = true;
                        self.request_keyframe_now();
                    } else {
                        self.fallback_to_tiles();
                    }
                }
            }
            Err(_) => {
                self.decoder_stalls = self.decoder_stalls.saturating_add(1);
                self.h264_err_streak = self.h264_err_streak.saturating_add(1);
                self.h264_empty_streak = 0;
                // 关键修复：绝不在首次报错时直接丢弃 self.h264（会丢失 MediaCodecDecoder 内部的 use_software 状态）；
                // 优先保留已切到软解或可原地切软解的实例并立刻请求关键帧恢复。
                let preserved_sw = if let Some(d) = &mut self.h264 {
                    if !self.h264_force_software && (d.is_software() || d.prefer_software()) {
                        self.h264_force_software = true;
                        d.reset_for_keyframe();
                        true
                    } else {
                        false
                    }
                } else {
                    false
                };
                if preserved_sw {
                    self.h264_err_streak = 0;
                    self.request_keyframe_now();
                    return;
                }
                if self.h264_err_streak >= 3
                    || (self.h264_frames == 0 && self.h264_err_streak >= 2)
                {
                    self.fallback_to_tiles();
                    return;
                }
                if let Some(d) = &mut self.h264 {
                    d.reset_for_keyframe();
                }
                let due = self
                    .key_requested
                    .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1));
                if due {
                    self.request_keyframe_now();
                }
            }
        }
    }

    /// 硬件 H.264 解码不可用或持续失败时自动退回 RFT3/RFT2 智能图块编码，确保任意设备始终可见画面。
    fn fallback_to_tiles(&mut self) {
        self.h264 = None;
        self.h264_factory = None;
        let _ = self.link.send(
            ChannelKind::Data,
            encode_caps(CAP_TILES | CAP_TILES_V2 | CAP_TILES_V3),
        );
        let _ = self.link.send(ChannelKind::Data, encode_keyframe_request());
    }

    /// 仅测试用：显式淘汰观看端 RFT3 缓存槽以注入缓存引用丢失故障。
    #[cfg(test)]
    pub(crate) fn evict_rft3_slot(&mut self, slot: u16) {
        self.rft3.evict_slot(slot);
    }

    /// 应用 `RFT3` 差值/缓存/CopyRect 图块包，保留稀疏脏矩形并即时回传缓存 ACK / 局部未命中重传请求。
    fn on_rft3(&mut self, payload: &[u8]) {
        let Ok(fb) = self.rft3.apply(payload) else {
            let due = self
                .key_requested
                .is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(1));
            if due {
                self.request_keyframe_now();
            }
            return;
        };
        self.rft3_frames = self.rft3_frames.saturating_add(1);
        self.rft3_cache_hits = self.rft3_cache_hits.saturating_add(u64::from(fb.cache_hits));
        if let Some((epoch, seq)) = fb.ack {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_tile_ack(epoch, seq));
        }
        if !fb.misses.is_empty() {
            // 单条 RFDMRQ 上限 32 块，超限时分片回传，避免大面积缓存未命中时丢失尾部图块。
            for chunk in fb.misses.chunks(32) {
                let _ = self
                    .link
                    .send(ChannelKind::Data, encode_tile_miss(fb.cache_epoch, chunk));
            }
        }
        self.present_rft3();
    }

    /// 把 `RFT3` 解码出的稀疏脏矩形逐区复制到共享画面，绝不把屏幕两对角合并成整屏拷贝。
    fn present_rft3(&mut self) {
        let (w, h) = self.rft3.size();
        if w == 0 || h == 0 {
            return;
        }
        let rects = self.rft3.take_dirty_rects();
        if rects.is_empty() {
            return;
        }
        let src = self.rft3.pixels();
        let mut buf = self.surface.lock();
        let resized = (buf.width, buf.height) != (w, h);
        if resized {
            buf.width = w;
            buf.height = h;
            buf.pixels = src.to_vec();
            buf.dirty = Some((0, 0, w, h));
            buf.dirty_rects.clear();
            buf.dirty_rects.push((0, 0, w, h));
            self.panel_dirty_full = true;
            self.panel_dirty_rects.clear();
        } else {
            let row = w as usize * 4;
            for &(x, y, rw, rh) in &rects {
                let cw = rw.min(w.saturating_sub(x));
                let ch = rh.min(h.saturating_sub(y));
                if cw == 0 || ch == 0 {
                    continue;
                }
                for r in y as usize..(y + ch) as usize {
                    let a = r * row + x as usize * 4;
                    let b = a + cw as usize * 4;
                    buf.pixels[a..b].copy_from_slice(&src[a..b]);
                }
                buf.dirty = Some(match buf.dirty {
                    None => (x, y, cw, ch),
                    Some((dx, dy, dw, dh)) => {
                        let (x0, y0) = (dx.min(x), dy.min(y));
                        let (x1, y1) = ((dx + dw).max(x + cw), (dy + dh).max(y + ch));
                        (x0, y0, x1 - x0, y1 - y0)
                    }
                });
                if buf.dirty_rects.len() < 32 {
                    buf.dirty_rects.push((x, y, cw, ch));
                } else {
                    // 超过上限时回退单包围盒。
                    let bb = buf.dirty;
                    buf.dirty_rects.clear();
                    if let Some(r) = bb {
                        buf.dirty_rects.push(r);
                    }
                }
                if !self.panel_dirty_full {
                    if self.panel_dirty_rects.len() < 32 {
                        self.panel_dirty_rects.push((x, y, cw, ch));
                    } else {
                        self.panel_dirty_full = true;
                        self.panel_dirty_rects.clear();
                    }
                }
            }
        }
        buf.seq += 1;
        drop(buf);
        self.frames += 1;
        self.capture_error = None;
    }

    /// 把解码后的变化区域复制到共享画面。
    fn present(&mut self) {
        let (w, h) = self.decoder.size();
        let dirty = self.decoder.take_dirty();
        let src = self.decoder.pixels();
        let mut buf = self.surface.lock();
        let full = (0, 0, w, h);
        let rect = if (buf.width, buf.height) != (w, h) {
            buf.width = w;
            buf.height = h;
            buf.pixels = vec![0; src.len()];
            full
        } else {
            match dirty {
                Some(d) => d,
                None => return,
            }
        };
        let (x, y, rw, rh) = rect;
        let row = w as usize * 4;
        for r in y as usize..(y + rh) as usize {
            let a = r * row + x as usize * 4;
            let b = a + rw as usize * 4;
            buf.pixels[a..b].copy_from_slice(&src[a..b]);
        }
        buf.dirty = Some(match buf.dirty {
            None => rect,
            Some((dx, dy, dw, dh)) => {
                let (x0, y0) = (dx.min(x), dy.min(y));
                let (x1, y1) = ((dx + dw).max(x + rw), (dy + dh).max(y + rh));
                (x0, y0, x1 - x0, y1 - y0)
            }
        });
        buf.dirty_rects.clear();
        buf.seq += 1;
        drop(buf);
        self.panel_dirty_full = true;
        self.panel_dirty_rects.clear();
        self.frames += 1;
        self.capture_error = None;
    }

    /// 心跳与超时；同步本机剪贴板。
    pub(crate) fn tick(&mut self, platform: &dyn PlatformBackend) {
        self.flush_pending_pointer();
        let now = self.now();
        self.session.handle_timeout(now);
        self.pump();
        if !self.active {
            return;
        }
        if self
            .peer_privacy_pending
            .is_some_and(|(_, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.peer_privacy_pending = None;
            self.privacy_feedback =
                Some("等待对方响应黑屏防窥超时，请检查连接或升级对方版本".to_owned());
        }
        let elapsed = self.fps_window_start.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let delta = self.frames.saturating_sub(self.fps_window_frames);
            self.fps = ((delta as f64) / elapsed.as_secs_f64()).round() as u32;
            self.fps_window_frames = self.frames;
            self.fps_window_start = Instant::now();
        }
        if self
            .last_ping
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(2))
        {
            self.send_ping();
        }
        let clip = self.granted.contains(Capability::ClipboardIn)
            || self.granted.contains(Capability::ClipboardOut);
        if clip && self.clipboard.is_none() {
            self.clipboard = ClipboardSync::new(platform);
        }
        if self.granted.contains(Capability::ClipboardIn)
            && let Some(c) = &mut self.clipboard
        {
            for msg in c.poll_frames(platform) {
                let _ = self.link.send(ChannelKind::Data, msg);
            }
        }
    }

    /// 对方是否允许接收文件。
    pub(crate) fn can_send_files(&self) -> bool {
        self.active && self.granted.contains(Capability::FileIn)
    }

    /// 对方是否允许浏览和下载远端文件。
    pub(crate) fn can_browse_files(&self) -> bool {
        self.active && self.granted.contains(Capability::FileOut)
    }

    /// 请求列举远端目录（空串表示对方主目录）。
    pub(crate) fn request_dir(&mut self, path: &str) {
        if self.can_browse_files() {
            let _ = self.link.send(ChannelKind::Data, encode_list_req(path));
        }
    }

    /// 请求下载远端单个文件到本机下载目录。
    pub(crate) fn request_download(&mut self, full_path: &str) -> bool {
        if !self.can_browse_files() {
            return false;
        }
        self.link
            .send(ChannelKind::Data, encode_download_req(full_path))
            .is_ok()
    }

    /// 设置远端后续上传的目标目录（空字符串恢复默认下载目录）。
    pub(crate) fn set_upload_dir(&mut self, dir: &str) {
        if self.can_send_files() {
            let _ = self.link.send(ChannelKind::Data, encode_set_upload_dir(dir));
        }
    }

    /// 请求在远端创建目录。
    pub(crate) fn request_mkdir(&mut self, full_path: &str) {
        if self.can_send_files() {
            let _ = self.link.send(ChannelKind::Data, encode_mkdir_req(full_path));
        }
    }

    /// 请求删除远端文件或目录。
    pub(crate) fn request_delete(&mut self, full_path: &str) {
        if self.can_send_files() {
            let _ = self.link.send(ChannelKind::Data, encode_delete_req(full_path));
        }
    }

    /// 请求重命名或移动远端文件/目录。
    pub(crate) fn request_rename(&mut self, from: &str, to: &str) {
        if self.can_send_files() {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_rename_req(from, to));
        }
    }

    /// 向远端发送真实系统级操作（`LockWorkStation` / `SendSAS` / 休眠 / 重启 / 关机），
    /// 并由被控端通过 `RFSY` `ActionResp` 回传真实成败结果（绝不伪报成功）。
    pub(crate) fn send_system_action(&mut self, action: SystemAction) -> bool {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return false;
        }
        self.link
            .send(ChannelKind::Data, encode_system_ctl(&SystemCtlMsg::ActionReq(action)))
            .is_ok()
    }

    /// 请求读取远端主输出音量。
    pub(crate) fn request_volume(&mut self) {
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_system_ctl(&SystemCtlMsg::VolumeGetReq));
        }
    }

    /// 请求设置远端主输出音量百分比和/或静音状态。
    pub(crate) fn set_remote_volume(&mut self, percent: Option<u8>, muted: Option<bool>) {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return;
        }
        let _ = self.link.send(
            ChannelKind::Data,
            encode_system_ctl(&SystemCtlMsg::VolumeSetReq { percent, muted }),
        );
    }

    /// 切换画质档位（智能混合 → 极清无损 → 流畅省流）并实时通知被控端。
    pub(crate) fn cycle_quality(&mut self) -> QualityMode {
        self.quality = self.quality.next();
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_quality(self.quality));
        }
        self.quality
    }

    /// 实时下发分辨率/帧率/码率流参数到被控端（`RFDCFG`，兼容旧版被控端）。
    pub(crate) fn apply_stream_config(&mut self) {
        if self.active {
            let bitrate_kbps = self.stream_bitrate_mbps.saturating_mul(1000);
            let _ = self.link.send(
                ChannelKind::Data,
                encode_stream_config(self.stream_max_width, self.stream_fps, bitrate_kbps),
            );
        }
    }

    /// 生成供 Horizon OS / Android 独立 3D 空间窗口同步的属性快照。
    pub(crate) fn spatial_panel_props(&self, trackpad: bool) -> SpatialPanelProps {
        SpatialPanelProps {
            brightness: (self.adjust.brightness * 100.0).round().clamp(-40.0, 40.0) as i8,
            contrast: (self.adjust.contrast * 100.0).round().clamp(70.0, 140.0) as u8,
            saturation: (self.adjust.saturation * 100.0).round().clamp(50.0, 150.0) as u8,
            color_temp: (self.adjust.color_temp * 100.0)
                .round()
                .clamp(-100.0, 100.0) as i8,
            sharpness: (self.adjust.sharpness * 100.0).round().clamp(0.0, 100.0) as u8,
            rotation_deg: self.adjust.rotation_deg,
            zoom_pct: (self.adjust.zoom * 100.0).round().clamp(100.0, 400.0) as u16,
            pan_x_milli: (self.adjust.pan_x * 1000.0).round().clamp(-500.0, 500.0) as i16,
            pan_y_milli: (self.adjust.pan_y * 1000.0).round().clamp(-500.0, 500.0) as i16,
            fill: self.adjust.fill,
            trackpad,
            read_only: self.read_only,
            curvature: (self.adjust.curvature * 100.0).round().clamp(0.0, 100.0) as u8,
        }
    }

    /// 当目标主机有多个显示器时，返回当前观看显示器的短标识（如 `屏2`）。
    pub(crate) fn display_short_label(&self) -> Option<String> {
        if self.displays.len() <= 1 {
            return None;
        }
        let cur = self.display?;
        let idx = self.displays.iter().position(|s| s.id == cur)?;
        Some(format!("屏{}", idx + 1))
    }

    fn send_ping(&mut self) {
        if self.active {
            self.last_ping = Some(Instant::now());
            let _ = self.link.send(ChannelKind::Data, encode_ping(self.now()));
        }
    }

    /// 切换本地只读锁；切入只读时立刻释放所有按住的按键与鼠标按钮。
    pub(crate) fn toggle_read_only(&mut self) {
        if !self.read_only {
            // send_raw 已经拒绝只读会话的事件，必须先释放再上锁。
            self.pending_pointer = None;
            self.release_all();
        }
        self.read_only = !self.read_only;
    }

    /// 向远端发送真实 `Ctrl+Alt+Delete`（`SystemAction::SendSas`）。
    pub(crate) fn send_ctrl_alt_del(&mut self) {
        let _ = self.send_system_action(SystemAction::SendSas);
    }

    /// 向远端发送真实锁屏指令（`SystemAction::LockScreen`）。
    pub(crate) fn send_lock_screen(&mut self) {
        let _ = self.send_system_action(SystemAction::LockScreen);
    }

    /// 触控 / XR 快捷单键轻点（支持携带粘滞修饰键 Ctrl / Alt / Shift / Win）。
    pub(crate) fn send_key_with_mods(
        &mut self,
        usage: u16,
        ctrl: bool,
        alt: bool,
        shift: bool,
        meta: bool,
    ) {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return;
        }
        let mut mods = Vec::new();
        if ctrl {
            mods.push(HidUsage::LEFT_CTRL);
        }
        if alt {
            mods.push(HidUsage::LEFT_ALT);
        }
        if shift {
            mods.push(HidUsage::LEFT_SHIFT);
        }
        if meta {
            mods.push(HidUsage::LEFT_GUI);
        }
        for &m in &mods {
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: true,
            });
        }
        if let Ok(u) = HidUsage::new(usage) {
            self.send_raw(InputEvent::Key {
                usage: u,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: u,
                pressed: false,
            });
        }
        for &m in mods.iter().rev() {
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: false,
            });
        }
    }

    /// 直接发送原始 HID 单键点按（绕过跨平台快捷键映射，确保 Mac 控制 Android 时「返回 / 主页 / 多任务 / 通知栏」精准触发）。
    pub(crate) fn send_raw_key_tap(&mut self, usage: u16) {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return;
        }
        self.flush_pending_pointer();
        if let Ok(k) = HidUsage::new(usage) {
            self.send_raw(InputEvent::Key {
                usage: k,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: k,
                pressed: false,
            });
        }
    }

    /// 触控 / XR 快捷组合键（按远端系统自动选用 ⌘ 或 Ctrl，如复制 `0x06`、粘贴 `0x19`）。
    pub(crate) fn send_peer_primary_shortcut(&mut self, key_usage: u16) {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return;
        }
        let mod_usage = if self.keys_for_peer.peer == Some(rf_platform::Os::MacOs) {
            0xE3 // Left GUI (⌘)
        } else {
            0xE0 // Left Ctrl
        };
        if let (Ok(m), Ok(k)) = (HidUsage::new(mod_usage), HidUsage::new(key_usage)) {
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: k,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: k,
                pressed: false,
            });
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: false,
            });
        }
    }

    /// 触控 / XR 切换远端窗口（macOS 发送 ⌘+Tab，Windows/Linux 发送 Alt+Tab）。
    pub(crate) fn send_app_switch(&mut self) {
        if !self.active || self.read_only || !self.granted.contains(Capability::Input) {
            return;
        }
        let mod_usage = if self.keys_for_peer.peer == Some(rf_platform::Os::MacOs) {
            0xE3 // Left GUI (⌘)
        } else {
            0xE2 // Left Alt
        };
        if let (Ok(m), Ok(tab)) = (HidUsage::new(mod_usage), HidUsage::new(0x2B)) {
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: tab,
                pressed: true,
            });
            self.send_raw(InputEvent::Key {
                usage: tab,
                pressed: false,
            });
            self.send_raw(InputEvent::Key {
                usage: m,
                pressed: false,
            });
        }
    }

    /// 移动端 / XR 软键盘或中文输入法提交的文字发送到远端：
    /// - 纯 ASCII 字符与换行/退格/Tab 按 US-QWERTY HID 键序逐键精准输入（兼容登录页、终端与密码框）；
    /// - 含中文或其他 Unicode 字符时，通过剪贴板通道同步到远端并自动触发远端粘贴（⌘+V / Ctrl+V）。
    pub(crate) fn send_text(&mut self, text: &str) {
        if text.is_empty()
            || !self.active
            || self.read_only
            || !self.granted.contains(Capability::Input)
        {
            return;
        }
        self.flush_pending_pointer();
        if text.chars().all(|c| ascii_char_to_hid(c).is_some()) {
            for ch in text.chars() {
                if let Some((usage, shift)) = ascii_char_to_hid(ch)
                    && let Ok(k) = HidUsage::new(usage)
                {
                    if shift {
                        self.send_raw(InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: true,
                        });
                    }
                    self.send_raw(InputEvent::Key {
                        usage: k,
                        pressed: true,
                    });
                    self.send_raw(InputEvent::Key {
                        usage: k,
                        pressed: false,
                    });
                    if shift {
                        self.send_raw(InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: false,
                        });
                    }
                }
            }
            return;
        }
        // 含中文/表情等非 ASCII 文字：优先推送远端剪贴板再触发粘贴。
        if self.granted.contains(Capability::ClipboardIn)
            && let Some(payload) = rf_session::encode_clipboard_text(text)
        {
            let _ = self.link.send(ChannelKind::Data, payload);
            self.send_peer_primary_shortcut(0x19); // V
        } else {
            // 若远端关闭了剪贴板权限，仍尽量逐字发送其中的 ASCII 部分。
            for ch in text.chars() {
                if let Some((usage, shift)) = ascii_char_to_hid(ch)
                    && let Ok(k) = HidUsage::new(usage)
                {
                    if shift {
                        self.send_raw(InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: true,
                        });
                    }
                    self.send_raw(InputEvent::Key {
                        usage: k,
                        pressed: true,
                    });
                    self.send_raw(InputEvent::Key {
                        usage: k,
                        pressed: false,
                    });
                    if shift {
                        self.send_raw(InputEvent::Key {
                            usage: HidUsage::LEFT_SHIFT,
                            pressed: false,
                        });
                    }
                }
            }
        }
    }

    /// 把当前远端画面保存为 PNG 截图到指定目录。
    pub(crate) fn save_screenshot(&self, dir: &Path) -> Result<PathBuf, String> {
        let (w, h, bgra) = {
            let b = self.surface.lock();
            if b.width == 0 || b.height == 0 || b.pixels.len() < (b.width * b.height * 4) as usize {
                return Err("当前尚未收到远端画面".to_owned());
            }
            (b.width, b.height, b.pixels.clone())
        };
        std::fs::create_dir_all(dir).map_err(|e| format!("无法创建目录：{e}"))?;
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = dir.join(format!("rustflows-shot-{ts}.png"));
        let mut rgba = vec![0u8; (w * h * 4) as usize];
        for (src, dst) in bgra.chunks_exact(4).zip(rgba.chunks_exact_mut(4)) {
            dst[0] = src[2];
            dst[1] = src[1];
            dst[2] = src[0];
            dst[3] = 255;
        }
        let file = std::fs::File::create(&path).map_err(|e| format!("无法创建截图文件：{e}"))?;
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().map_err(|e| e.to_string())?;
        writer.write_image_data(&rgba).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// 切换远端「隐私黑屏防窥」（等待对端真实状态回传确认，避免按钮乐观翻转与乱跳）。
    pub(crate) fn set_peer_privacy(&mut self, enabled: bool) {
        if !self.active || !self.granted.contains(Capability::Input) {
            return;
        }
        if let Some((want, at)) = self.peer_privacy_pending
            && want == enabled
            && at.elapsed() < Duration::from_secs(2)
        {
            return;
        }
        self.peer_privacy_pending = Some((enabled, Instant::now()));
        if let Err(e) = self.link.send(ChannelKind::Data, encode_privacy_set(enabled)) {
            self.peer_privacy_pending = None;
            self.privacy_feedback = Some(format!("发送黑屏防窥指令失败：{e}"));
        }
    }

    /// 切换当前会话「解除控制后自动熄灭远端屏幕」。
    pub(crate) fn set_peer_sleep_on_disconnect(&mut self, enabled: bool) {
        if self.active && self.granted.contains(Capability::Input) {
            self.peer_sleep_on_disconnect = enabled;
            let _ = self
                .link
                .send(ChannelKind::Data, encode_sleep_on_disconnect_set(enabled));
        }
    }

    /// 把文件发给对方。
    pub(crate) fn send_file(&mut self, path: &std::path::Path) -> Result<(), String> {
        if !self.can_send_files() {
            return Err("对方没有允许接收文件".to_owned());
        }
        self.outbox
            .send(self.link.clone(), path)
            .map_err(|e| e.to_string())
    }

    /// 请求读取远端设备设置快照（仅同账号且对方允许时返回可写快照）。
    pub(crate) fn request_remote_settings(&mut self) {
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_remote_settings_get());
        }
    }

    /// 向远端设备提交设置修改补丁。
    pub(crate) fn update_remote_settings(&mut self, patch: RemoteSettingsPatch) {
        if self.active {
            let _ = self
                .link
                .send(ChannelKind::Data, encode_remote_settings_update(&patch));
        }
    }

    /// 切换到对方的另一块显示器。
    pub(crate) fn select_display(&mut self, id: u32) {
        if self.displays.iter().any(|s| s.id == id) && self.display != Some(id) {
            self.display = Some(id);
            let _ = self.link.send(ChannelKind::Data, encode_select(id));
        }
    }

    /// 热更新统一键位配置（不断开会话，已按住的键按原映射释放）。
    pub(crate) fn set_keymap(&mut self, keymap: KeymapConfig) {
        self.keymap = keymap;
        self.keys_for_peer.set_config(keymap);
    }

    fn send(&mut self, event: InputEvent) {
        let mapped = self.keys_for_peer.map(event);
        self.send_raw(mapped);
    }

    fn send_raw(&mut self, event: InputEvent) {
        if self.active && !self.read_only && self.granted.contains(Capability::Input) {
            let now = self.now();
            let _ = self.session.send_input(now, event);
            self.pump();
        }
    }

    fn release_video_memory(&mut self) {
        self.decoder.release_memory();
        self.rft3.release_memory();
        self.h264 = None;
        self.pending_video.clear();
        self.surface.clear();
        self.pending_pointer = None;
        self.last_pointer = None;
    }

    fn flush_pending_pointer(&mut self) {
        if let Some(ev) = self.pending_pointer.take() {
            if let InputEvent::PointerAbsolute { display, x, y } = ev {
                self.last_pointer = Some((display.0, x, y));
            }
            self.last_pointer_at = Some(Instant::now());
            self.send(ev);
        }
    }

    /// 画面上的输入。
    pub(crate) fn input(&mut self, input: VideoInput) {
        self.input_on_display(self.input_id, None, input);
    }

    /// 画面上的输入（支持覆盖目标显示器 ID，用于同主机多显示器副屏借道主会话输入租约）。
    pub(crate) fn input_on_display(
        &mut self,
        source: usize,
        display_override: Option<u32>,
        input: VideoInput,
    ) {
        // 同一输入租约可能被几个面板共用。仅当前来源能结束一次按压。
        if matches!(
            input,
            VideoInput::Key { pressed: true, .. } | VideoInput::Button { pressed: true, .. }
        ) && self.held_source != source
        {
            self.release_all();
            self.held_source = source;
        }
        match input {
            VideoInput::PointerMove { x, y } => {
                let Some(display) = display_override.or(self.display) else {
                    return;
                };
                let n = |v: f64| (v.clamp(0.0, 1.0) * 65535.0).round() as u16;
                let (nx, ny) = (n(x), n(y));
                self.pointer_source = source;
                let coords = (display, nx, ny);
                if self.last_pointer == Some(coords) && self.pending_pointer.is_none() {
                    return;
                }
                let ev = InputEvent::PointerAbsolute {
                    display: DisplayId(display),
                    x: nx,
                    y: ny,
                };
                let due = self
                    .last_pointer_at
                    .is_none_or(|t| t.elapsed() >= DESKTOP_POINTER_COALESCE);
                if due {
                    self.pending_pointer = None;
                    self.last_pointer = Some(coords);
                    self.last_pointer_at = Some(Instant::now());
                    self.send(ev);
                    if self
                        .last_focus_hint_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(100))
                    {
                        self.last_focus_hint_at = Some(Instant::now());
                        let _ = self.link.send(ChannelKind::Data, encode_focus_hint(nx, ny));
                    }
                } else {
                    self.pending_pointer = Some(ev);
                }
            }
            VideoInput::Button { button, pressed } => {
                if let Ok(b) = MouseButton::from_wire(u32::from(button)) {
                    let bit = 1u8 << (button - 1);
                    if !pressed && (self.held_source != source || self.buttons & bit == 0) {
                        return;
                    }
                    self.flush_pending_pointer();
                    if pressed {
                        self.buttons |= bit;
                    } else {
                        self.buttons &= !bit;
                    }
                    self.send(InputEvent::Button { button: b, pressed });
                }
            }
            VideoInput::Wheel { dx, dy } => {
                self.flush_pending_pointer();
                self.send(InputEvent::Wheel { dx, dy });
            }
            VideoInput::Key { usage, pressed } => {
                if !pressed && (self.held_source != source || !self.keys.contains(&usage)) {
                    return;
                }
                self.flush_pending_pointer();
                if let Ok(u) = HidUsage::new(usage) {
                    if pressed {
                        self.keys.insert(usage);
                    } else {
                        self.keys.remove(&usage);
                    }
                    self.send(InputEvent::Key { usage: u, pressed });
                }
            }
            VideoInput::Text(text) => {
                self.send_text(&text);
            }
            VideoInput::FocusLost => {
                self.release_source(source);
            }
        }
    }

    /// 释放指定来源借用的输入，不影响当前已接手的另一块面板。
    pub(crate) fn release_source(&mut self, source: usize) {
        if self.pointer_source == source {
            self.pending_pointer = None;
        }
        if self.held_source == source {
            self.release_all();
        }
    }

    /// 松开所有按住的键和按钮。
    fn release_all(&mut self) {
        for usage in std::mem::take(&mut self.keys) {
            if let Ok(u) = HidUsage::new(usage) {
                self.send(InputEvent::Key {
                    usage: u,
                    pressed: false,
                });
            }
        }
        for button in 1..=5u8 {
            if self.buttons & (1 << (button - 1)) != 0
                && let Ok(b) = MouseButton::from_wire(u32::from(button))
            {
                self.send(InputEvent::Button {
                    button: b,
                    pressed: false,
                });
            }
        }
        self.buttons = 0;
    }

    /// 开启或关闭远端实时声音播放（向被控端发送 `RFAUC` 控制消息）。
    pub(crate) fn set_audio_enabled(&mut self, on: bool) {
        self.audio.set_enabled(on);
        if self.active && self.granted.contains(Capability::Audio) {
            let _ = self.link.send(ChannelKind::Data, encode_audio_set(on));
        }
    }

    /// 主动断开。
    pub(crate) fn disconnect(&mut self) {
        if self.audio.is_enabled() {
            let _ = self.link.send(ChannelKind::Data, encode_audio_set(false));
        }
        self.audio.set_enabled(false);
        self.release_all();
        self.release_video_memory();
        self.session.close(CloseReason::LocalDisconnect);
        self.pump();
        self.link.close();
        self.active = false;
        self.closed.get_or_insert_with(|| "已断开".to_owned());
    }
}

/// 将常见 ASCII 字符（含大写与符号、回车/退格/Tab）映射为 `(USB HID usage, 是否需要 Shift)`。
pub(crate) fn ascii_char_to_hid(ch: char) -> Option<(u16, bool)> {
    let pair = match ch {
        'a'..='z' => (0x04 + (ch as u16 - b'a' as u16), false),
        'A'..='Z' => (0x04 + (ch as u16 - b'A' as u16), true),
        '1'..='9' => (0x1E + (ch as u16 - b'1' as u16), false),
        '0' => (0x27, false),
        '\n' | '\r' => (0x28, false),
        '\x08' => (0x2A, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        _ => return None,
    };
    Some(pair)
}

pub(crate) fn percentile_u32(samples: &VecDeque<u32>, pct: usize) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    let mut sorted: Vec<u32> = samples.iter().copied().collect();
    sorted.sort_unstable();
    let idx = ((sorted.len() - 1) * pct.min(100)) / 100;
    sorted.get(idx).copied()
}

#[cfg(test)]
mod text_tests {
    use super::ascii_char_to_hid;

    #[test]
    fn ascii_text_maps_to_hid_with_shift() {
        assert_eq!(ascii_char_to_hid('a'), Some((0x04, false)));
        assert_eq!(ascii_char_to_hid('A'), Some((0x04, true)));
        assert_eq!(ascii_char_to_hid('!'), Some((0x1E, true)));
        assert_eq!(ascii_char_to_hid('\n'), Some((0x28, false)));
        assert_eq!(ascii_char_to_hid('\t'), Some((0x2B, false)));
        assert_eq!(ascii_char_to_hid('中'), None);
    }
}
