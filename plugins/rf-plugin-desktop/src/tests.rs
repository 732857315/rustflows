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

/// 手动联调用：用真实的屏幕采集作为被控端，在测试代码中直接同意第一个请求，运行 20 秒。
/// `RF_DESKTOP_LIVE_PORT=47812 cargo test -p rf-plugin-desktop live_agent -- --ignored --nocapture`
#[test]
#[ignore]
fn live_agent_with_real_capture() {
    let port: u16 = std::env::var("RF_DESKTOP_LIVE_PORT").map_or(47812, |p| p.parse().unwrap());
    let mut agent = Agent::new(AGENT).with_view(Box::new(|link, displays| {
        stream::start(link, displays, real_media())
    }));
    let id = Identity::generate().unwrap();
    agent.start(&id, None, port);
    let p = platform();
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        agent.tick(&p);
        if agent.conn.as_ref().is_some_and(|c| c.prompt.is_some()) {
            println!(
                "同意请求（测试代码），验证码 {}",
                agent.conn.as_ref().unwrap().code()
            );
            agent.decide(true, &p);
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
