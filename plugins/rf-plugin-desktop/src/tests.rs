//! 远程桌面端到端：真实的 TLS 连接，平台层为模拟对象（模拟两块显示器的画面与键鼠注入）。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rf_platform::{
    BackendInfo, DisplayDesc, EncodedVideo, InputInjector, Permission, PermissionState,
    PlatformBackend, PlatformError, ScreenFrame, ScreenRect, ScreenStream, VideoDecoder,
    VideoEncoder,
};

use crate::stream::{Capture, DecoderFactory, EncoderFactory, Media};

use super::*;

#[derive(Debug, Clone, PartialEq)]
enum Injected {
    Abs(u32, u16, u16),
    Button(u8, bool),
    Key(u16, bool),
    Wheel(i32, i32),
}

#[derive(Clone, Default)]
struct Mock {
    injected: Arc<Mutex<Vec<Injected>>>,
    /// 剪贴板：变化计数与文字。
    board: Arc<Mutex<(u64, String)>>,
}

struct MockInjector(Arc<Mutex<Vec<Injected>>>);

impl InputInjector for MockInjector {
    fn pointer_absolute(&mut self, display: u32, x: u16, y: u16) {
        self.0.lock().unwrap().push(Injected::Abs(display, x, y));
    }
    fn pointer_relative(&mut self, _dx: i32, _dy: i32) {}
    fn button(&mut self, button: u8, pressed: bool) {
        self.0
            .lock()
            .unwrap()
            .push(Injected::Button(button, pressed));
    }
    fn wheel(&mut self, dx: i32, dy: i32) {
        self.0.lock().unwrap().push(Injected::Wheel(dx, dy));
    }
    fn key(&mut self, usage: u16, pressed: bool) {
        self.0.lock().unwrap().push(Injected::Key(usage, pressed));
    }
}

impl PlatformBackend for Mock {
    fn info(&self) -> BackendInfo {
        BackendInfo::unimplemented("mock")
    }
    fn permission(&self, _p: Permission) -> PermissionState {
        PermissionState::Granted
    }
    fn displays(&self) -> Vec<DisplayDesc> {
        let d = |id, x, width, height, primary| DisplayDesc {
            id,
            rect: ScreenRect {
                x,
                y: 0.0,
                width,
                height,
            },
            primary,
        };
        vec![
            d(1, 0.0, 1000.0, 800.0, true),
            d(7, -800.0, 800.0, 600.0, false),
        ]
    }
    fn input_injector(&self) -> Result<Box<dyn InputInjector>, PlatformError> {
        Ok(Box::new(MockInjector(self.injected.clone())))
    }
    fn clipboard_change_count(&self) -> Option<u64> {
        Some(self.board.lock().unwrap().0)
    }
    fn clipboard_text(&self) -> Option<String> {
        Some(self.board.lock().unwrap().1.clone())
    }
    fn set_clipboard_text(&self, text: &str) -> Result<(), PlatformError> {
        let mut b = self.board.lock().unwrap();
        b.0 += 1;
        b.1 = text.to_owned();
        Ok(())
    }
}

/// 模拟画面：显示器 1 为 100×80，显示器 7 为 80×60，每行带 16 字节填充。
fn picture(display: u32) -> ScreenFrame {
    let (w, h) = if display == 1 { (100, 80) } else { (80, 60) };
    let stride = w as usize * 4 + 16;
    let mut data = vec![0xEE; stride * h as usize];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let i = y * stride + x * 4;
            data[i..i + 4].copy_from_slice(&[x as u8, y as u8, display as u8, 255]);
        }
    }
    ScreenFrame {
        width: w,
        height: h,
        stride,
        data,
    }
}

fn compact(f: &ScreenFrame) -> Vec<u8> {
    (0..f.height as usize)
        .flat_map(|y| f.data[y * f.stride..y * f.stride + f.width as usize * 4].to_vec())
        .collect()
}

struct MockStream(Option<ScreenFrame>);

impl ScreenStream for MockStream {
    fn latest(&mut self) -> Option<ScreenFrame> {
        self.0.take()
    }
}

fn pump(
    agent: &mut Agent,
    viewer: &mut Viewer,
    mock: &Mock,
    done: impl Fn(&Agent, &Viewer) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        agent.tick(mock);
        while let Some(ev) = viewer.link().try_recv() {
            viewer.on_link(ev, mock);
        }
        viewer.tick(mock);
        if done(agent, viewer) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn shows(viewer: &Viewer, f: &ScreenFrame) -> bool {
    let b = viewer.surface.lock();
    (b.width, b.height) == (f.width, f.height) && b.pixels == compact(f)
}

/// 被控端（带 `media`）与观看端（可选 H.264 解码器）经真实 TLS 建立会话。
fn session(media: Media, decoder: Option<DecoderFactory>) -> (Agent, Viewer) {
    session_as(media, decoder, &Identity::generate().unwrap())
}

fn session_as(
    media: Media,
    decoder: Option<DecoderFactory>,
    agent_id: &Identity,
) -> (Agent, Viewer) {
    let mut agent = Agent::new(AGENT).with_view(Box::new(move |link, displays| {
        stream::start(link, displays, media.clone())
    }));
    let viewer_id = Identity::generate().unwrap();
    agent.start(agent_id, None, 0);
    let port = agent.listening().unwrap().port();
    let link = rf_link::connect(&format!("127.0.0.1:{port}"), &viewer_id, None, None).unwrap();
    (
        agent,
        Viewer::new(Arc::new(link), decoder, true, std::env::temp_dir()),
    )
}

fn mock_capture() -> Capture {
    Arc::new(|display, _| Ok(Box::new(MockStream(Some(picture(display)))) as Box<dyn ScreenStream>))
}

/// 模拟的“H.264”：Annex B 中只有一个 NAL，内容为宽、高和紧凑像素；记录关键帧的次数。
struct MockEncoder {
    keyframes: Arc<Mutex<u32>>,
    first: bool,
}

impl VideoEncoder for MockEncoder {
    fn encode(
        &mut self,
        f: &ScreenFrame,
        force: bool,
    ) -> Result<Option<EncodedVideo>, PlatformError> {
        let key = force || std::mem::take(&mut self.first);
        if key {
            *self.keyframes.lock().unwrap() += 1;
        }
        let mut data = vec![0, 0, 0, 1, if key { 0x65 } else { 0x41 }];
        data.extend_from_slice(&f.width.to_be_bytes());
        data.extend_from_slice(&f.height.to_be_bytes());
        data.extend_from_slice(&compact(f));
        Ok(Some(EncodedVideo {
            keyframe: key,
            data,
        }))
    }
}

struct MockDecoder;

impl VideoDecoder for MockDecoder {
    fn decode(&mut self, d: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
        let w = u32::from_be_bytes([d[5], d[6], d[7], d[8]]);
        let h = u32::from_be_bytes([d[9], d[10], d[11], d[12]]);
        Ok(Some(ScreenFrame {
            width: w,
            height: h,
            stride: w as usize * 4,
            data: d[13..].to_vec(),
        }))
    }
}

/// 双方都支持 H.264 时改用 H.264：画面一致，切换显示器时从关键帧开始。
#[test]
fn h264_is_negotiated_when_both_sides_support_it() {
    let mock = Mock::default();
    let keyframes: Arc<Mutex<u32>> = Arc::default();
    let k = keyframes.clone();
    let encoder: EncoderFactory = Arc::new(move |_, _, fps, rate| {
        assert!(fps > 0 && rate >= 1_000_000);
        Ok(Box::new(MockEncoder {
            keyframes: k.clone(),
            first: true,
        }) as Box<dyn VideoEncoder>)
    });
    let decoder: DecoderFactory = Arc::new(|| Ok(Box::new(MockDecoder) as Box<dyn VideoDecoder>));
    let media = Media {
        capture: mock_capture(),
        encoder: Some(encoder),
        decoder: None,
    };
    let (mut agent, mut viewer) = session(media, Some(decoder));
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &mock);
    assert!(pump(&mut agent, &mut viewer, &mock, |_, v| v
        .displays
        .len()
        == 2));
    // 显式切换到流畅档测试双端 H.264 协商（默认 Smart 在 RFT3 下对单帧静态画面有意保持无损分块）。
    viewer.cycle_quality(); // Smart -> Lossless
    viewer.cycle_quality(); // Lossless -> Fast
    // 切换显示器以产生一帧新画面（此时对方已知道观看端支持 H.264）。
    viewer.select_display(7);
    let second = picture(7);
    assert!(
        pump(&mut agent, &mut viewer, &mock, |_, v| v.h264_frames > 0
            && shows(v, &second)),
        "没有通过 H.264 收到画面"
    );
    assert!(*keyframes.lock().unwrap() >= 1, "新画面应从关键帧开始");
    viewer.disconnect();
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .is_none()));
    agent.stop();
}

#[test]
fn remote_desktop_end_to_end_over_tls() {
    let mock = Mock::default();
    let requested: Arc<Mutex<Vec<u32>>> = Arc::default();
    let log = requested.clone();
    let capture: Capture = Arc::new(move |display, max_width| {
        assert!(max_width >= 640);
        log.lock().unwrap().push(display);
        Ok(Box::new(MockStream(Some(picture(display)))) as Box<dyn ScreenStream>)
    });
    let media = Media {
        capture,
        encoder: None,
        decoder: None,
    };
    let (mut agent, mut viewer) = session(media, None);

    // 1. 需要被控端同意；同意前看不到画面。
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    assert!(viewer.surface.lock().width == 0);
    agent.decide(true, &mock);

    // 2. 收到主显示器的画面与显示器列表，授予画面与键鼠。
    let main = picture(1);
    assert!(
        pump(&mut agent, &mut viewer, &mock, |_, v| shows(v, &main)),
        "没有收到主显示器的画面"
    );
    assert!(viewer.granted.contains(Capability::Input));
    assert!(pump(&mut agent, &mut viewer, &mock, |_, v| v
        .displays
        .len()
        == 2));
    assert_eq!(viewer.display, Some(1));

    // 3. 画面上的指针、按钮、滚轮注入到对方的对应显示器。
    viewer.input(VideoInput::PointerMove { x: 0.5, y: 0.25 });
    viewer.input(VideoInput::Button {
        button: 1,
        pressed: true,
    });
    viewer.input(VideoInput::Button {
        button: 1,
        pressed: false,
    });
    viewer.input(VideoInput::Wheel { dx: 0, dy: -40 });
    let want = [
        Injected::Abs(1, 32768, 16384),
        Injected::Button(1, true),
        Injected::Button(1, false),
        Injected::Wheel(0, -40),
    ];
    assert!(
        pump(&mut agent, &mut viewer, &mock, |_, _| mock
            .injected
            .lock()
            .unwrap()
            .len()
            >= 4),
        "输入没有注入"
    );
    assert_eq!(mock.injected.lock().unwrap()[..4], want[..]);

    // 4. 切换到另一块显示器：重新采集并发送完整画面，之后的指针落在该显示器上。
    viewer.select_display(7);
    let second = picture(7);
    assert!(
        pump(&mut agent, &mut viewer, &mock, |_, v| shows(v, &second)),
        "切换显示器后没有收到画面"
    );
    assert_eq!(*requested.lock().unwrap(), vec![1, 7]);
    viewer.input(VideoInput::PointerMove { x: 1.0, y: 0.0 });
    assert!(pump(&mut agent, &mut viewer, &mock, |_, _| mock
        .injected
        .lock()
        .unwrap()
        .contains(&Injected::Abs(7, 65535, 0))));

    // 5. 画面失去焦点时松开按住的键。
    viewer.input(VideoInput::Key {
        usage: 0x04,
        pressed: true,
    });
    viewer.input(VideoInput::FocusLost);
    assert!(pump(&mut agent, &mut viewer, &mock, |_, _| mock
        .injected
        .lock()
        .unwrap()
        .contains(&Injected::Key(0x04, false))));

    // 6. 断开：被控端结束会话并停止推流。
    viewer.disconnect();
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .is_none()));
    agent.stop();
}

#[test]
fn page_offers_connect_by_ip_without_devices() {
    let dir = std::env::temp_dir().join(format!("rf-desktop-page-{}", std::process::id()));
    let media = Media {
        capture: Arc::new(|_, _| Err(PlatformError::Unsupported)),
        encoder: None,
        decoder: None,
    };
    let mut p = DesktopPlugin::new(dir.clone(), None, media);
    assert_eq!(p.pages()[0].id, PAGE);
    let v = p.view(PAGE);
    assert!(v.actions().contains(&CONNECT));
    let _ = std::fs::remove_dir_all(dir);
}

/// 手动联调用，使用真实屏幕采集，限本机回环地址，运行 20 秒，最多同意一个请求。
/// `RF_DESKTOP_LIVE_PORT=47812 cargo test -p rf-plugin-desktop live_agent -- --ignored --nocapture`
#[test]
#[ignore]
fn live_agent_with_real_capture() {
    let port: u16 = std::env::var("RF_DESKTOP_LIVE_PORT").map_or(47812, |p| p.parse().unwrap());
    let mut agent = Agent::new(AGENT).with_view(Box::new(|link, displays| {
        stream::start(link, displays, real_media())
    }));
    let id = Identity::generate().unwrap();
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    agent.start_addrs(&id, None, &[addr]);
    assert!(agent.listening().is_some_and(|a| a.ip().is_loopback()));
    let mut accepted = false;
    let p = platform();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        agent.tick(&p);
        if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
            agent.decide(!accepted, &p);
            accepted = true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    agent.stop();
}

/// 被控端与观看端各用自己的模拟平台（各自的剪贴板）。
fn pump2(
    agent: &mut Agent,
    agent_mock: &Mock,
    viewer: &mut Viewer,
    viewer_mock: &Mock,
    done: impl Fn(&Agent, &Viewer) -> bool,
) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        agent.tick(agent_mock);
        while let Some(ev) = viewer.link().try_recv() {
            viewer.on_link(ev, viewer_mock);
        }
        viewer.tick(viewer_mock);
        if done(agent, viewer) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn transfer_session(dir: &std::path::Path, prefs: rf_session::Prefs) -> (Agent, Viewer) {
    let prefs_path = rf_session::prefs_path(dir);
    prefs.save(&prefs_path).unwrap();
    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let mut agent = Agent::new(AGENT)
        .with_view(Box::new(move |link, displays| {
            stream::start(link, displays, media.clone())
        }))
        .with_transfers(prefs_path, dir.join("received"));
    let agent_id = Identity::generate().unwrap();
    let viewer_id = Identity::generate().unwrap();
    agent.start(&agent_id, None, 0);
    let port = agent.listening().unwrap().port();
    let link = rf_link::connect(&format!("127.0.0.1:{port}"), &viewer_id, None, None).unwrap();
    (
        agent,
        Viewer::new(Arc::new(link), None, true, std::env::temp_dir()),
    )
}

/// 会话中两端的剪贴板互通，拖入的文件保存到对方的接收目录。
#[test]
fn clipboard_and_files_flow_during_a_session() {
    let dir = std::env::temp_dir().join(format!("rf-desktop-xfer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (am, vm) = (Mock::default(), Mock::default());
    am.set_clipboard_text("连接前 A").unwrap();
    let (mut agent, mut viewer) = transfer_session(&dir, rf_session::Prefs::default());
    assert!(pump2(&mut agent, &am, &mut viewer, &vm, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &am);
    assert!(pump2(&mut agent, &am, &mut viewer, &vm, |_, v| v.can_send_files()));

    // 观看端复制 → 被控端可以粘贴。
    vm.set_clipboard_text("来自观看端").unwrap();
    assert!(
        pump2(&mut agent, &am, &mut viewer, &vm, |_, _| am
            .clipboard_text()
            .as_deref()
            == Some("来自观看端")),
        "被控端没有收到剪贴板"
    );
    // 被控端复制 → 观看端可以粘贴。
    am.set_clipboard_text("来自被控端").unwrap();
    assert!(
        pump2(&mut agent, &am, &mut viewer, &vm, |_, _| vm
            .clipboard_text()
            .as_deref()
            == Some("来自被控端")),
        "观看端没有收到剪贴板"
    );

    // 拖入文件：对方收到并保存，回执带回保存的文件名。
    let file = dir.join("照片.dat");
    let data: Vec<u8> = (0..(rf_session::CHUNK as usize + 999))
        .map(|i| (i * 13) as u8)
        .collect();
    std::fs::write(&file, &data).unwrap();
    viewer.send_file(&file).unwrap();
    assert!(
        pump2(&mut agent, &am, &mut viewer, &vm, |_, v| v.outbox.items[0]
            .result
            .is_some()),
        "没有收到回执"
    );
    assert_eq!(
        viewer.outbox.items[0].result,
        Some(Ok("照片.dat".to_owned()))
    );
    assert_eq!(
        std::fs::read(dir.join("received").join("照片.dat")).unwrap(),
        data
    );
    viewer.disconnect();
    assert!(pump2(&mut agent, &am, &mut viewer, &vm, |a, _| a
        .conn
        .is_none()));
    agent.stop();

    // 被控端关闭剪贴板与接收文件后，这两项不再授予。
    let off = rf_session::Prefs {
        clipboard: false,
        receive_files: false,
        ..rf_session::Prefs::default()
    };
    let (mut agent, mut viewer) = transfer_session(&dir, off);
    assert!(pump2(&mut agent, &am, &mut viewer, &vm, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &am);
    assert!(pump2(&mut agent, &am, &mut viewer, &vm, |_, v| v.active));
    assert!(!viewer.can_send_files());
    assert!(!viewer.granted.contains(Capability::ClipboardIn));
    viewer.disconnect();
    agent.stop();
    let _ = std::fs::remove_dir_all(dir);
}

/// 多设备宫格模式：两路并发远端桌面同时呈现，仅活动图块接收输入，切换焦点时释放上一个图块的按键。
#[test]
fn multi_device_grid_routes_input_only_to_active_tile() {
    let dir = std::env::temp_dir().join(format!("rf-desktop-grid-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mock1 = Mock::default();
    let mock2 = Mock::default();
    let media = || Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let (mut agent1, mut viewer1) = session(media(), None);
    let (mut agent2, mut viewer2) = session(media(), None);

    assert!(pump(&mut agent1, &mut viewer1, &mock1, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent1.decide(true, &mock1);
    assert!(pump(&mut agent1, &mut viewer1, &mock1, |_, v| v.active));

    assert!(pump(&mut agent2, &mut viewer2, &mock2, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent2.decide(true, &mock2);
    assert!(pump(&mut agent2, &mut viewer2, &mock2, |_, v| v.active));

    let mut plugin = DesktopPlugin::new(dir.clone(), None, media());
    plugin.viewers.push(viewer1);
    plugin.viewers.push(viewer2);
    plugin.active_viewer = 0;
    plugin.grid_mode = true;

    // 宫格视图渲染出 2 个图块，仅第 0 个为活动状态。
    let view = plugin.home();
    let grid = view.blocks.iter().find_map(|b| match b {
        rf_plugin::Block::VideoGrid { tiles, .. } => Some(tiles),
        _ => None,
    });
    let tiles = grid.expect("应渲染多设备宫格");
    assert_eq!(tiles.len(), 2);
    assert!(tiles[0].active && !tiles[1].active);

    // 向当前活动图块 0 发送按键按下，然后切换到图块 1：图块 0 必须自动释放按键，新按键只落到图块 1。
    plugin.video_input(
        PAGE,
        VideoInput::Key {
            usage: 0x04,
            pressed: true,
        },
    );
    plugin.act(PAGE, SELECT_VIEWER[1]);
    plugin.video_input(
        PAGE,
        VideoInput::Key {
            usage: 0x05,
            pressed: true,
        },
    );

    let mut ok = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        agent1.tick(&mock1);
        agent2.tick(&mock2);
        let a1 = mock1.injected.lock().unwrap();
        let a2 = mock2.injected.lock().unwrap();
        if a1.contains(&Injected::Key(0x04, true))
            && a1.contains(&Injected::Key(0x04, false))
            && a2.contains(&Injected::Key(0x05, true))
        {
            assert!(
                !a1.contains(&Injected::Key(0x05, true)),
                "非活动图块 0 不应收到图块 1 的按键"
            );
            assert!(
                !a2.contains(&Injected::Key(0x04, true)),
                "非活动图块 1 不应收到图块 0 的按键"
            );
            ok = true;
            break;
        }
        drop(a1);
        drop(a2);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(ok, "多设备宫格焦点切换与输入隔离未生效");

    plugin.disconnect_all();
    agent1.stop();
    agent2.stop();
    let _ = std::fs::remove_dir_all(dir);
}

/// 真实插件路径跨网回归：DesktopPlugin 挂接 Personal（账号发现关闭）+ 真实 RelayServer/RelayStandby，
/// 直连 127.0.0.1:1 失败，连续 4 轮均必须通过在线中继成功建链且双向指纹匹配（无 USB/LAN 驻留干扰）。
#[test]
fn desktop_plugin_connect_device_record_uses_relay_with_personal_discovery_off_4_rounds() {
    use rf_link::{PathKind, RelayConfig, RelayServer, RelayStandby};

    let base = std::env::temp_dir().join(format!(
        "rf-desktop-relay-plugin-{}-{}",
        std::process::id(),
        Instant::now().elapsed().as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&base);
    let dir_ctl = base.join("ctl");
    let hub = rf_personal::memory::MemoryHub::default();
    let pers = rf_personal::Personal::with_backend(
        &dir_ctl,
        "macOS",
        Box::new(|_| None), // 关闭账号发现，无 Git 账号
        Box::new(move |_, token| hub.repo(token)),
    );
    let ctl_id = Identity::load_or_create(&dir_ctl.join("identity")).unwrap();
    let agent_id = Arc::new(Identity::generate().unwrap());
    let agent_fp = agent_id.fingerprint();

    let relay = RelayServer::start(RelayConfig {
        listen: std::net::SocketAddr::from(([127, 0, 0, 1], 0)),
        ..RelayConfig::default()
    })
    .unwrap();
    let relay_addr = relay.local_addr().to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    let standby = RelayStandby::start(
        relay_addr.clone(),
        RelayService::Desktop,
        None,
        agent_id.clone(),
        tx,
        None,
    )
    .unwrap();

    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let mut plugin = DesktopPlugin::new(dir_ctl.clone(), Some(pers), media);

    let record = rf_personal::DeviceRecord {
        name: "RemoteDesktop".to_owned(),
        os: "Windows".to_owned(),
        fingerprint: agent_fp.to_string(),
        addrs: vec!["127.0.0.1".to_owned()],
        services: std::collections::BTreeMap::from([("desktop".to_owned(), 1)]), // 127.0.0.1:1 直连必败
        relay: Some(relay_addr.clone()),
        owner: None,
        updated: 0,
    };

    for round in 0..4 {
        let dl = Instant::now() + Duration::from_secs(5);
        while !standby.is_connected() && Instant::now() < dl {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(standby.is_connected(), "round {round} standby not connected");
        plugin.connecting = None;
        plugin.connect_device_record(record.clone());
        let conn = plugin.connecting.take().expect("DesktopPlugin 应启动拨号");
        let ctl_link = conn
            .rx
            .recv_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("DesktopPlugin 跨网中继应建链成功");
        let agent_link = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ctl_link.path_kind(), PathKind::Relay);
        assert_eq!(ctl_link.peer_fingerprint(), agent_fp);
        assert_eq!(agent_link.peer_fingerprint(), ctl_id.fingerprint());
    }
    let _ = std::fs::remove_dir_all(base);
}

/// 独立 3D 空间面板完整故障注入回归：
/// 1. 异步拉起延迟 300ms（is_spatial_panel_open 暂为 false）绝不提前清空槽位；
/// 2. JNI 推帧返回 false 时 panel_pushed_seq 绝不前进，下一帧补推成功；
/// 3. 主窗清空 buf.dirty_rects 后，独立面板仍走独立的 panel_dirty_rects 局部按区推送；
/// 4. 关闭并重开面板后清零 panel_pushed_seq、立即发 RFDKEY 关键帧请求并恢复整帧推送。
#[test]
fn spatial_panel_300ms_delayed_launch_jni_fail_retry_sparse_rects_and_reopen_keyframe() {
    type RectBatch = Vec<(u32, u32, u32, u32)>;

    #[derive(Clone, Default)]
    struct PanelMock {
        open: Arc<std::sync::atomic::AtomicBool>,
        accept_push: Arc<std::sync::atomic::AtomicBool>,
        full_pushes: Arc<Mutex<usize>>,
        rect_pushes: Arc<Mutex<Vec<RectBatch>>>,
    }
    impl PlatformBackend for PanelMock {
        fn info(&self) -> BackendInfo {
            BackendInfo::unimplemented("panel-mock")
        }
        fn permission(&self, _p: Permission) -> PermissionState {
            PermissionState::Granted
        }
        fn is_spatial_panel_open(&self, _slot: usize) -> bool {
            self.open.load(std::sync::atomic::Ordering::SeqCst)
        }
        fn push_spatial_panel_frame(
            &self,
            _slot: usize,
            _width: u32,
            _height: u32,
            _bgra: &[u8],
        ) -> bool {
            if !self.accept_push.load(std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            *self.full_pushes.lock().unwrap() += 1;
            true
        }
        fn push_spatial_panel_frame_rects(
            &self,
            _slot: usize,
            _width: u32,
            _height: u32,
            _bgra: &[u8],
            rects: &[(u32, u32, u32, u32)],
        ) -> bool {
            if !self.accept_push.load(std::sync::atomic::Ordering::SeqCst) {
                return false;
            }
            self.rect_pushes.lock().unwrap().push(rects.to_vec());
            true
        }
    }

    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let (mut agent, mut viewer) = session(media, None);
    let base_mock = Mock::default();
    assert!(pump(&mut agent, &mut viewer, &base_mock, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &base_mock);
    assert!(pump(&mut agent, &mut viewer, &base_mock, |_, v| v.frames > 0));

    let pm = PanelMock::default();
    let launch_at = Instant::now();
    viewer.panel_slot = Some(0);
    viewer.panel_launch_at = Some(launch_at);
    viewer.panel_pushed_seq = 0;
    viewer.panel_dirty_full = true;

    // 1. 延迟 300ms 未完成 onCreate：槽位必须保留！
    assert!(!sync_viewer_spatial_panel(
        &mut viewer,
        &pm,
        launch_at + Duration::from_millis(300),
    ));
    assert_eq!(viewer.panel_slot, Some(0), "300ms 延迟启动期内绝不能清空 panel_slot");

    // 2. 350ms 面板打开但首帧 JNI 推帧失败：panel_pushed_seq 绝不能错误推进！
    pm.open.store(true, std::sync::atomic::Ordering::SeqCst);
    pm.accept_push.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(!sync_viewer_spatial_panel(
        &mut viewer,
        &pm,
        launch_at + Duration::from_millis(350),
    ));
    assert_eq!(viewer.panel_pushed_seq, 0, "JNI 推帧失败绝不能标记为已推送");

    // 3. 恢复可推送，下一 tick 成功推送整帧并推进 panel_pushed_seq。
    pm.accept_push.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(sync_viewer_spatial_panel(
        &mut viewer,
        &pm,
        launch_at + Duration::from_millis(360),
    ));
    assert_eq!(*pm.full_pushes.lock().unwrap(), 1);
    assert!(viewer.panel_pushed_seq > 0);
    assert!(!viewer.panel_dirty_full);

    // 4. 模拟主窗 GPU 清空 buf.dirty_rects，独立面板依然通过专用 panel_dirty_rects 按区推送。
    {
        let mut b = viewer.surface.lock();
        b.dirty_rects.clear();
        b.seq += 1;
    }
    viewer.panel_dirty_rects.push((0, 0, 64, 64));
    viewer.panel_dirty_rects.push((36, 16, 64, 64));
    assert!(sync_viewer_spatial_panel(
        &mut viewer,
        &pm,
        launch_at + Duration::from_millis(380),
    ));
    assert_eq!(pm.rect_pushes.lock().unwrap().len(), 1);
    assert_eq!(pm.rect_pushes.lock().unwrap()[0].len(), 2);

    // 5. 关闭超过宽限期 -> 槽位清理；重开面板 -> 请求关键帧并恢复整帧推送。
    pm.open.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(!sync_viewer_spatial_panel(
        &mut viewer,
        &pm,
        launch_at + PANEL_LAUNCH_GRACE + Duration::from_millis(100),
    ));
    assert_eq!(viewer.panel_slot, None);
    assert_eq!(viewer.panel_pushed_seq, 0);

    viewer.panel_slot = Some(0);
    viewer.panel_launch_at = Some(Instant::now());
    viewer.panel_pushed_seq = 0;
    viewer.panel_dirty_full = true;
    viewer.request_keyframe_now();
    pm.open.store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(sync_viewer_spatial_panel(&mut viewer, &pm, Instant::now()));
    assert_eq!(*pm.full_pushes.lock().unwrap(), 2);

    viewer.disconnect();
    agent.stop();
}

/// H.264 故障注入回归：
/// 1. 首帧出图后连续 60 次 Ok(None) 不再永久冻屏：触发关键帧请求、软件解码切换并在仍无输出时平稳退回图块；
/// 2. 硬解报错但 prefer_software() 成功时，原地保留 self.h264 并以软件模式持续出帧（不再丢解码器导致软件回退失效）。
#[test]
fn h264_post_first_frame_60_empty_recovers_and_sw_fallback_survives_error() {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    // --- 场景 1：首帧后连续 60 次无输出（Ok(None)） ---
    struct PostFirstStallDecoder {
        calls: Arc<AtomicU32>,
        sw_switches: Arc<AtomicU32>,
        sw: bool,
    }
    impl VideoDecoder for PostFirstStallDecoder {
        fn decode(&mut self, _d: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                Ok(Some(ScreenFrame {
                    width: 64,
                    height: 64,
                    stride: 256,
                    data: vec![0x33u8; 64 * 64 * 4],
                }))
            } else {
                Ok(None)
            }
        }
        fn is_software(&self) -> bool {
            self.sw
        }
        fn prefer_software(&mut self) -> bool {
            self.sw_switches.fetch_add(1, Ordering::SeqCst);
            self.sw = true;
            true
        }
    }

    let calls1 = Arc::new(AtomicU32::new(0));
    let sw1 = Arc::new(AtomicU32::new(0));
    let c1 = calls1.clone();
    let s1 = sw1.clone();
    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let (mut agent1, mut viewer1) = session(
        media.clone(),
        Some(Arc::new(move || {
            Ok(Box::new(PostFirstStallDecoder {
                calls: c1.clone(),
                sw_switches: s1.clone(),
                sw: false,
            }) as Box<dyn VideoDecoder>)
        })),
    );
    // 送入首帧（正常出图），再连续送入 60 个无输出 H.264 包 -> 自动原地切换软件解码并请求关键帧；
    // 若软件解码再连续 60 次无输出 -> 彻底退回 RFT3/RFT2 图块，绝不永久冻屏！
    viewer1.on_h264(64, 64, &[0, 0, 0, 1, 0x65]);
    assert_eq!(viewer1.h264_frames, 1);
    for _ in 0..60 {
        viewer1.on_h264(64, 64, &[0, 0, 0, 1, 0x41]);
    }
    assert_eq!(sw1.load(Ordering::SeqCst), 1, "首帧后连续 60 次无输出应尝试切换软件解码");
    assert_eq!(viewer1.active_codec_label(), "H.264 软件");
    for _ in 0..60 {
        viewer1.on_h264(64, 64, &[0, 0, 0, 1, 0x41]);
    }
    assert!(
        viewer1.active_codec_label() != "H.264 硬件" && viewer1.active_codec_label() != "H.264 软件",
        "软件解码仍持续无输出达到 60 次后必须彻底退回图块避免永久冻屏，实际 {}",
        viewer1.active_codec_label()
    );
    viewer1.disconnect();
    agent1.stop();

    // --- 场景 2：硬解报错时原地切软件 H.264 并继续正常出帧（绝不丢弃解码器实例）---
    struct HwFailThenSwOkDecoder {
        sw: Arc<AtomicBool>,
    }
    impl VideoDecoder for HwFailThenSwOkDecoder {
        fn decode(&mut self, _d: &[u8]) -> Result<Option<ScreenFrame>, PlatformError> {
            if !self.sw.load(Ordering::SeqCst) {
                return Err(PlatformError::Failed("hw codec timeout".into()));
            }
            Ok(Some(ScreenFrame {
                width: 64,
                height: 64,
                stride: 256,
                data: vec![0x77u8; 64 * 64 * 4],
            }))
        }
        fn is_software(&self) -> bool {
            self.sw.load(Ordering::SeqCst)
        }
        fn prefer_software(&mut self) -> bool {
            self.sw.store(true, Ordering::SeqCst);
            true
        }
    }

    let sw_flag = Arc::new(AtomicBool::new(false));
    let sw_flag_c = sw_flag.clone();
    let (mut agent2, mut viewer2) = session(
        media,
        Some(Arc::new(move || {
            Ok(Box::new(HwFailThenSwOkDecoder {
                sw: sw_flag_c.clone(),
            }) as Box<dyn VideoDecoder>)
        })),
    );
    viewer2.on_h264(64, 64, &[0, 0, 0, 1, 0x65]);
    assert!(sw_flag.load(Ordering::SeqCst), "硬解报错应触发 prefer_software()");
    assert_eq!(viewer2.active_codec_label(), "H.264 软件", "软件回退成功后绝不能丢弃 self.h264");
    // 下一帧立即由软件解码器输出画面！
    viewer2.on_h264(64, 64, &[0, 0, 0, 1, 0x65]);
    assert_eq!(viewer2.h264_frames, 1);
    viewer2.disconnect();
    agent2.stop();
}

/// 本机模拟多轮主窗 + 独立面板渲染/输入到显示延迟对照（严格标注 [LOCAL-SIM]，绝不替代 Quest 真机实测）。
#[test]
fn simulated_main_window_and_panel_pipeline_latency_bench() {
    use rf_codec::{BgraRef, Rft3Encoder, tiles::TileMode};

    let (w, h) = (1920u32, 1080u32);
    let mut base = vec![30u8; (w * h * 4) as usize];
    for i in (0..base.len()).step_by(4) {
        base[i + 3] = 255;
    }
    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let (mut agent, mut viewer) = session(media, None);
    let mock = Mock::default();
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &mock);
    assert!(pump(&mut agent, &mut viewer, &mock, |_, v| v.active));

    let mut enc = Rft3Encoder::new();
    let mut main_us = Vec::with_capacity(40);
    let mut panel_rect_counts = Vec::with_capacity(40);
    for i in 0..40u32 {
        // 模拟打字/光标在两个局部区域更新
        let mut frame = base.clone();
        let px0 = ((100 + (i as usize % 8) * 12) * w as usize + 200) * 4;
        frame[px0] = (i * 13) as u8;
        frame[px0 + 1] = 220;
        let t0 = Instant::now();
        let mut pkts = Vec::new();
        let _ = enc.encode(
            BgraRef {
                width: w,
                height: h,
                stride: w as usize * 4,
                data: &frame,
            },
            1 << 20,
            TileMode::Lossless,
            |p| {
                pkts.push(p);
                true
            },
        );
        for p in pkts {
            viewer.on_link(
                rf_link::LinkEvent::Frame {
                    kind: rf_proto::ChannelKind::Video,
                    payload: p,
                },
                &mock,
            );
        }
        main_us.push(t0.elapsed().as_micros() as u32);
        panel_rect_counts.push(viewer.panel_dirty_rects.len());
        viewer.panel_dirty_rects.clear();
        viewer.panel_dirty_full = false;
        base = frame;
    }
    main_us.sort_unstable();
    let p50 = main_us[main_us.len() / 2];
    let p95 = main_us[(main_us.len() * 95) / 100];
    let avg_rects = panel_rect_counts.iter().skip(1).sum::<usize>() as f64
        / (panel_rect_counts.len() - 1) as f64;
    assert!(viewer.rft3_frames >= 40);
    assert!(avg_rects <= 2.5, "局部打字更新每帧脏矩形应 <=2.5，实际 {avg_rects:.2}");
    eprintln!(
        "[LOCAL-SIM-1080P-PIPELINE] 40 rounds RFT3 encode+decode+present: P50={:.2}ms P95={:.2}ms avg_panel_dirty_rects={:.2}",
        f64::from(p50) / 1000.0,
        f64::from(p95) / 1000.0,
        avg_rects
    );
    viewer.disconnect();
    agent.stop();
}

/// 真实桌面插件 RFT3 端到端发收链路回归：
/// 经真实 TLS `Agent` + `stream::start(ScreenVideoStream)` + `Viewer::drain_link_prioritized` 验证：
/// 1. 能力协商自动走 RFT3 且 `RFDTAC` ACK 闭环促成 A→B→A 真实缓存复用（`rft3_cache_hits > 0`）；
/// 2. 注入 >32 块（40 块）接收端缓存淘汰 + 连续微变（触发 CacheRef MISS 与 MISS 到达前的 XOR），
///    验证 `RFDMRQ` 32 块分片回传、服务端合并、无损补发与最终 `Viewer.surface` 100% 逐像素一致。
#[test]
fn desktop_plugin_real_rft3_send_recv_ack_miss_xor_and_chunked_recovery_over_tls() {
    use std::collections::VecDeque;

    struct QueueStream(Arc<Mutex<VecDeque<ScreenFrame>>>);
    impl ScreenStream for QueueStream {
        fn latest(&mut self) -> Option<ScreenFrame> {
            self.0.lock().unwrap().pop_front()
        }
    }

    let make_frame = |w: u32, h: u32, seed: u8| -> ScreenFrame {
        let stride = w as usize * 4;
        let mut data = vec![0u8; stride * h as usize];
        for y in 0..h as usize {
            for x in 0..w as usize {
                let p = y * stride + x * 4;
                // 低熵离散色条纹（UI/代码风格），确保 Smart/Lossless 下严格走无损分块与缓存。
                let tx = (x / 64) as u8;
                let ty = (y / 64) as u8;
                let fg = ((x % 9) < 3 && (y % 7) < 3) ^ (((tx + ty + seed) & 1) == 0);
                let bgra = if fg {
                    [200u8.wrapping_sub(tx.wrapping_mul(7)), 180u8.wrapping_sub(ty.wrapping_mul(9)), seed, 255]
                } else {
                    [30u8.wrapping_add(tx), 28u8.wrapping_add(ty), 26, 255]
                };
                data[p..p + 4].copy_from_slice(&bgra);
            }
        }
        ScreenFrame {
            width: w,
            height: h,
            stride,
            data,
        }
    };

    // 512×320 = 8×5 = 40 块（大于单条 RFDMRQ 的 32 块上限，直接覆盖分片回传路径！）。
    let (w, h) = (512u32, 320u32);
    let frame_a = make_frame(w, h, 17);
    let frame_b = make_frame(w, h, 91);
    let mut frame_a_mut = frame_a.clone();
    // 修改所有 40 块首字节，使 MISS 到达前可能触发同块 XOR 或局部差异。
    for ty in 0..5usize {
        for tx in 0..8usize {
            let p = (ty * 64) * frame_a_mut.stride + (tx * 64) * 4;
            frame_a_mut.data[p] ^= 0x5A;
        }
    }

    let queue: Arc<Mutex<VecDeque<ScreenFrame>>> = Arc::new(Mutex::new(VecDeque::new()));
    let q_cap = queue.clone();
    let media = Media {
        capture: Arc::new(move |_, _| Ok(Box::new(QueueStream(q_cap.clone())) as Box<dyn ScreenStream>)),
        encoder: None,
        decoder: None,
    };
    let (mut agent, mut viewer) = session(media, None);
    let mock = Mock::default();

    let pump_real = |agent: &mut Agent,
                     viewer: &mut Viewer,
                     mock: &Mock,
                     done: &dyn Fn(&Agent, &Viewer) -> bool|
     -> bool {
        let deadline = Instant::now() + Duration::from_secs(6);
        while Instant::now() < deadline {
            agent.tick(mock);
            let _ = viewer.drain_link_prioritized(mock, Duration::from_millis(10));
            viewer.tick(mock);
            if done(agent, viewer) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(4));
        }
        false
    };

    assert!(pump_real(&mut agent, &mut viewer, &mock, &|a, _| {
        a.conn.as_ref().is_some_and(|c| c.prompt.is_some())
    }));
    agent.decide(true, &mock);
    assert!(pump_real(&mut agent, &mut viewer, &mock, &|_, v| v.active));
    // 给 RFDCAP(CAP_TILES_V3) 几个 tick 到达被控端，并显式切到 Lossless 确保 100% 无损逐像素对照。
    viewer.cycle_quality(); // Smart -> Lossless
    for _ in 0..8 {
        agent.tick(&mock);
        let _ = viewer.drain_link_prioritized(&mock, Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(5));
    }

    // 1. 推送 A -> B，建立全部 40 块已确认缓存并核对 Viewer.surface 逐像素一致。
    queue.lock().unwrap().push_back(frame_a.clone());
    assert!(
        pump_real(&mut agent, &mut viewer, &mock, &|_, v| {
            v.rft3_frames > 0 && shows(v, &frame_a)
        }),
        "真实桌面插件链路应通过 RFT3 呈现首帧 A 且逐像素一致"
    );
    queue.lock().unwrap().push_back(frame_b.clone());
    assert!(
        pump_real(&mut agent, &mut viewer, &mock, &|_, v| shows(v, &frame_b)),
        "真实桌面插件链路应呈现帧 B 且逐像素一致"
    );
    // 确保帧 A 与帧 B 的 RFDTAC ACK 均已到达 ScreenVideoStream::on_data。
    for _ in 0..10 {
        agent.tick(&mock);
        let _ = viewer.drain_link_prioritized(&mock, Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(5));
    }

    // 2. 切回 A：验证真实 TLS 链路上的 RFDTAC 闭环触发 RFT3 缓存短 ID 命中！
    let hits_before = viewer.rft3_cache_hits;
    queue.lock().unwrap().push_back(frame_a.clone());
    assert!(
        pump_real(&mut agent, &mut viewer, &mock, &|_, v| {
            v.rft3_cache_hits > hits_before && shows(v, &frame_a)
        }),
        "真实桌面插件链路 A→B→A 必须命中 RFT3 已确认缓存，hits_before={hits_before} actual={}",
        viewer.rft3_cache_hits
    );

    // 3. 切到 B，淘汰观看端全部 40 块缓存后仅推送静态帧 A：
    //    全部 40 块触发 CacheRef MISS（> 单条 RFDMRQ 的 32 块上限），必须经分片回传与合并全部无损补齐！
    queue.lock().unwrap().push_back(frame_b.clone());
    assert!(pump_real(&mut agent, &mut viewer, &mock, &|_, v| shows(v, &frame_b)));
    for slot in 0..128u16 {
        viewer.evict_rft3_slot(slot);
    }
    queue.lock().unwrap().push_back(frame_a.clone());
    assert!(
        pump_real(&mut agent, &mut viewer, &mock, &|_, v| shows(v, &frame_a)),
        "静态 40 块缓存未命中必须经 32+8 分片 RFDMRQ 完整补齐，不能截断丢失后 8 块"
    );

    // 4. 再次切到 B 并重新确认缓存后，淘汰全部缓存槽，连续快速推送 A 和 A_mut（触发 MISS 未到达前的同块 XOR），
    //    验证真实桌面插件链路下绝不静默错叠且最终与 A_mut 100% 逐像素一致！
    for _ in 0..10 {
        agent.tick(&mock);
        let _ = viewer.drain_link_prioritized(&mock, Duration::from_millis(10));
        std::thread::sleep(Duration::from_millis(5));
    }
    queue.lock().unwrap().push_back(frame_b.clone());
    assert!(pump_real(&mut agent, &mut viewer, &mock, &|_, v| shows(v, &frame_b)));
    for slot in 0..128u16 {
        viewer.evict_rft3_slot(slot);
    }
    {
        let mut q = queue.lock().unwrap();
        q.push_back(frame_a.clone());
        q.push_back(frame_a_mut.clone());
    }
    assert!(
        pump_real(&mut agent, &mut viewer, &mock, &|_, v| shows(v, &frame_a_mut)),
        "40 块缓存淘汰 + 连续微变 XOR 后，真实桌面插件必须经 RFDMRQ 恢复至与 A_mut 100% 逐像素一致"
    );

    viewer.disconnect();
    assert!(pump_real(&mut agent, &mut viewer, &mock, &|a, _| a.conn.is_none()));
    agent.stop();
}

#[test]
fn panel_release_reaches_remote_before_read_only_or_detach() {
    let mock = Mock::default();
    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let dir = std::env::temp_dir().join(format!("rf-panel-release-{}", std::process::id()));
    let mut plugin = DesktopPlugin::new(dir.clone(), None, media.clone());
    let (mut agent, mut viewer) = session(media, None);
    assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
        .conn
        .as_ref()
        .is_some_and(|c| c.prompt.is_some())));
    agent.decide(true, &mock);
    assert!(pump(&mut agent, &mut viewer, &mock, |_, v| v.active
        && v.granted.contains(Capability::Input)));
    plugin.viewers.push(viewer);

    for action in [TOGGLE_READONLY, POPOUT_PANEL, RECALL_ALL_PANELS] {
        plugin.viewers[0].panel_slot = Some(2);
        mock.injected.lock().unwrap().clear();
        let press = VideoInput::Key {
            usage: 0x04,
            pressed: true,
        };
        plugin.video_input(PAGE, press.clone());
        plugin.video_input(
            PAGE,
            VideoInput::Button {
                button: 1,
                pressed: true,
            },
        );
        plugin.act(PAGE, action);
        if action == TOGGLE_READONLY {
            assert!(plugin.viewers[0].read_only);
            plugin.video_input(PAGE, press);
            plugin.act(PAGE, TOGGLE_READONLY);
        } else {
            assert_eq!(plugin.viewers[0].panel_slot, None);
        }
        // A subsequent event is a transport barrier for all releases on this channel.
        plugin.video_input(PAGE, VideoInput::Wheel { dx: 0, dy: -40 });
        assert!(pump(&mut agent, &mut plugin.viewers[0], &mock, |_, _| mock
            .injected
            .lock()
            .unwrap()
            .contains(&Injected::Wheel(0, -40))));
        let actual = mock.injected.lock().unwrap().clone();
        assert_eq!(
            actual,
            vec![
                Injected::Key(0x04, true),
                Injected::Button(1, true),
                Injected::Key(0x04, false),
                Injected::Button(1, false),
                Injected::Wheel(0, -40),
            ],
            "unbalanced input on {action:?}"
        );
    }
    plugin.disconnect_all();
    agent.stop();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn borrowed_panel_releases_only_its_own_input() {
    let mock = Mock::default();
    let media = Media {
        capture: mock_capture(),
        encoder: None,
        decoder: None,
    };
    let dir = std::env::temp_dir().join(format!("rf-panel-borrow-{}", std::process::id()));
    let mut plugin = DesktopPlugin::new(dir.clone(), None, media.clone());
    let host = Identity::generate().unwrap();
    let mut agents = Vec::new();
    for _ in 0..2 {
        let (mut agent, mut viewer) = session_as(media.clone(), None, &host);
        assert!(pump(&mut agent, &mut viewer, &mock, |a, _| a
            .conn
            .as_ref()
            .is_some_and(|c| c.prompt.is_some())));
        agent.decide(true, &mock);
        assert!(pump(&mut agent, &mut viewer, &mock, |_, v| v.active
            && v.display.is_some()));
        plugin.viewers.push(viewer);
        agents.push(agent);
    }
    // 模拟副屏没有独立租约。两条链路来自同一个身份，只有主链路实际承载输入。
    plugin.viewers[1].granted = plugin.viewers[1].granted.without(Capability::Input);
    plugin.viewers[1].select_display(7);
    plugin.viewers[1].panel_slot = Some(1);
    plugin.select_viewer(1);
    assert!(plugin.viewer_can_control(1));
    let press = VideoInput::Button {
        button: 1,
        pressed: true,
    };
    plugin.video_input(PAGE, press.clone());
    plugin.act(PAGE, TOGGLE_READONLY);
    plugin.video_input(PAGE, press.clone());
    plugin.act(PAGE, TOGGLE_READONLY);
    plugin.video_input(PAGE, press.clone());
    plugin.select_viewer(0);
    plugin.video_input(PAGE, press);
    // 旧面板关闭和迟到的 UP 不得影响新面板同一按钮；用滚轮作为顺序标记。
    plugin.detach_panel(1);
    let release = VideoInput::Button {
        button: 1,
        pressed: false,
    };
    plugin.send_viewer_input(1, release.clone());
    plugin.video_input(PAGE, VideoInput::Wheel { dx: 0, dy: 10 });
    plugin.video_input(PAGE, release);
    plugin.video_input(PAGE, VideoInput::Wheel { dx: 0, dy: -10 });
    assert!(pump(
        &mut agents[0],
        &mut plugin.viewers[0],
        &mock,
        |_, _| mock
            .injected
            .lock()
            .unwrap()
            .contains(&Injected::Wheel(0, -10))
    ));
    let actual = mock.injected.lock().unwrap().clone();
    assert_eq!(
        actual,
        vec![
            Injected::Button(1, true),
            Injected::Button(1, false),
            Injected::Button(1, true),
            Injected::Button(1, false),
            Injected::Button(1, true),
            Injected::Wheel(0, 10),
            Injected::Button(1, false),
            Injected::Wheel(0, -10),
        ]
    );
    plugin.disconnect_all();
    for mut agent in agents {
        agent.stop();
    }
    let _ = std::fs::remove_dir_all(dir);
}
