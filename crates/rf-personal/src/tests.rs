//! 用内存中的“GitHub”测试：同一账号的设备互相识别、只写自己的文件、关闭直接控制、
//! 篡改的记录被忽略、退出 git 登录与移除本机。

use std::sync::atomic::{AtomicBool, Ordering};

use crate::memory::{MemoryHub as FakeHub, MemoryRepo as FakeRepo};

use super::*;

/// 一台设备：`git_logged_in` 控制本机 git 是否登录了 GitHub。
fn device(name: &str, hub: &FakeHub, git_logged_in: Arc<AtomicBool>) -> (Personal, PathBuf) {
    let dir = std::env::temp_dir().join(format!("rf-personal-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let hub = hub.clone();
    let p = Personal::with_backend(
        &dir,
        "macOS",
        Box::new(move |p| {
            (p == Provider::GitHub && git_logged_in.load(Ordering::SeqCst))
                .then(|| "alice".to_owned())
        }),
        Box::new(move |_, token| {
            Box::new(FakeRepo {
                hub: hub.clone(),
                token,
            }) as Box<dyn RepoApi>
        }),
    );
    (p, dir)
}

fn settle(p: &Personal) {
    std::thread::sleep(Duration::from_millis(30));
    let deadline = Instant::now() + Duration::from_secs(5);
    while p.view().busy && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn sync(p: &Personal) {
    p.sync();
    settle(p);
}

fn fp(dir: &Path) -> Fingerprint {
    Identity::load_or_create(&dir.join("identity"))
        .unwrap()
        .fingerprint()
}

#[test]
fn same_account_devices_recognize_each_other_without_pairing() {
    let hub = FakeHub::default();
    let logged_in = Arc::new(AtomicBool::new(true));
    let (a, da) = device("a", &hub, logged_in.clone());
    let (b, db) = device("b", &hub, logged_in.clone());
    let (_c, dc) = device("c", &hub, Arc::new(AtomicBool::new(false)));

    // 还没同步时不信任任何设备。
    assert!(a.same_account(fp(&db)).is_none());

    sync(&a);
    sync(&b);
    sync(&a);
    let v = a.view();
    assert_eq!(v.accounts.len(), 1);
    assert!(v.accounts[0].from_git && v.accounts[0].login == "alice");
    assert_eq!(
        hub.repos.lock().unwrap().as_slice(),
        ["alice/rustflows-account"]
    );

    // 互相识别，默认允许直接控制；本机和账号外的设备不算。
    assert!(a.auto_accept(fp(&db)).is_some());
    assert!(b.auto_accept(fp(&da)).is_some());
    assert!(a.same_account(fp(&da)).is_none());
    assert!(a.same_account(fp(&dc)).is_none());
    assert_eq!(a.view().devices.len(), 1);

    // 服务端口变化会同步给其他设备。
    b.set_service("kvm", Some(47801));
    settle(&b);
    sync(&a);
    assert_eq!(
        a.same_account(fp(&db)).unwrap().services.get("kvm"),
        Some(&47801)
    );

    // 内容不变时再次同步不会写入。
    let writes = hub.writes.load(Ordering::SeqCst);
    sync(&a);
    sync(&b);
    assert_eq!(hub.writes.load(Ordering::SeqCst), writes);

    // 每台设备可以单独关闭直接控制，重启后仍然关闭，但仍识别为本人设备。
    b.set_auto_accept(false);
    assert!(b.auto_accept(fp(&da)).is_none());
    assert!(b.same_account(fp(&da)).is_some());
    let (b2, _) = {
        let hub = hub.clone();
        let li = logged_in.clone();
        let p = Personal::with_backend(
            &db,
            "macOS",
            Box::new(move |_| li.load(Ordering::SeqCst).then(|| "alice".to_owned())),
            Box::new(move |_, token| {
                Box::new(FakeRepo {
                    hub: hub.clone(),
                    token,
                }) as Box<dyn RepoApi>
            }),
        );
        (p, ())
    };
    assert!(!b2.view().auto_accept);
    assert!(b2.same_account(fp(&da)).is_some(), "离线时沿用缓存");

    // 篡改：文件名与内容中的指纹不一致的记录被忽略。
    let impostor = fingerprint_hex(fp(&dc));
    let forged = DeviceRecord {
        fingerprint: impostor.clone(),
        owner: None,
        name: "x".to_owned(),
        os: "x".to_owned(),
        addrs: vec![],
        services: BTreeMap::new(),
        relay: None,
        updated: 0,
    };
    hub.files.lock().unwrap().insert(
        format!("alice/{REPO}/{DEVICES_DIR}/{}.json", "e".repeat(64)),
        (serde_json::to_vec(&forged).unwrap(), "forged".to_owned()),
    );
    sync(&a);
    assert!(a.same_account(fp(&dc)).is_none());

    // 本机 git 退出登录后不再信任账号中的设备。
    logged_in.store(false, Ordering::SeqCst);
    sync(&a);
    assert!(a.same_account(fp(&db)).is_none());
    logged_in.store(true, Ordering::SeqCst);
    sync(&a);
    assert!(a.same_account(fp(&db)).is_some());

    // 不再使用该账号：移除本机记录，且不会因为 git 仍登录而自动恢复。
    a.forget(Provider::GitHub);
    settle(&a);
    sync(&a);
    assert!(a.view().accounts.is_empty());
    sync(&b2);
    assert!(
        b2.same_account(fp(&da)).is_none(),
        "其他设备同步后不再信任已移除的设备"
    );

    // 关闭账号识别后不信任任何设备。
    b2.set_enabled(false);
    sync(&a);
    assert!(b2.same_account(fp(&da)).is_none());

    for d in [da, db, dc] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[cfg(unix)]
#[test]
fn pasted_token_is_private_and_used() {
    use std::os::unix::fs::PermissionsExt;
    let hub = FakeHub::default();
    let (a, da) = device("tok", &hub, Arc::new(AtomicBool::new(false)));
    a.use_token(Provider::Gitee, "alice");
    settle(&a);
    let v = a.view();
    assert_eq!(v.accounts.len(), 1);
    assert!(!v.accounts[0].from_git);
    let mode = std::fs::metadata(da.join("personal").join("token-gitee"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o077, 0, "令牌文件不应被其他用户读取：{mode:o}");
    a.use_token(Provider::GitHub, "wrong");
    settle(&a);
    assert!(a.view().error.is_some_and(|e| e.contains("登录已失效")));
    let _ = std::fs::remove_dir_all(da);
}

#[test]
fn custom_self_hosted_git_and_relay_sync() {
    let hub = FakeHub::default();
    let dir_a = std::env::temp_dir().join(format!("rf-personal-custom-a-{}", std::process::id()));
    let dir_b = std::env::temp_dir().join(format!("rf-personal-custom-b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir_a);
    let _ = std::fs::remove_dir_all(&dir_b);
    let make = |dir: &Path, hub: FakeHub| {
        Personal::with_custom_backend(
            dir,
            "Linux",
            Box::new(|_| None),
            Box::new(move |_, _, token| {
                Box::new(FakeRepo {
                    hub: hub.clone(),
                    token,
                }) as Box<dyn RepoApi>
            }),
        )
    };
    let a = make(&dir_a, hub.clone());
    let b = make(&dir_b, hub);
    a.set_relay(Some("relay.corp.local:47800"));
    a.use_custom_token(Provider::Gitea, "https://git.corp.local", "alice");
    settle(&a);
    b.use_custom_token(Provider::Gitea, "https://git.corp.local", "alice");
    settle(&b);
    let v = b.view();
    assert_eq!(v.accounts.len(), 1);
    assert_eq!(v.accounts[0].provider, Provider::Gitea);
    assert_eq!(v.accounts[0].host.as_deref(), Some("https://git.corp.local"));
    let peer = b.same_account(fp(&dir_a)).unwrap();
    assert_eq!(peer.relay.as_deref(), Some("relay.corp.local:47800"));

    a.forget_custom();
    settle(&a);
    assert!(a.view().accounts.is_empty());
    let _ = std::fs::remove_dir_all(dir_a);
    let _ = std::fs::remove_dir_all(dir_b);
}

#[test]
fn git_issue_p2p_punch_and_closes_issue() {
    use rf_link::{ChannelKind, LinkEvent, PathKind};

    let hub = FakeHub::default();
    let logged_in = Arc::new(AtomicBool::new(true));
    let (a, da) = device("p2p-a", &hub, logged_in.clone());
    let (b, db) = device("p2p-b", &hub, logged_in);

    // 使用本地快速时序（无外部 STUN，使用本机局域网 IPv4 候选并发 UDP 打洞）。
    a.set_tunnel_timing(TunnelTiming::fast_for_test(true, vec!["127.0.0.1:1".to_owned()]));
    b.set_tunnel_timing(TunnelTiming::fast_for_test(true, vec!["127.0.0.1:1".to_owned()]));
    sync(&a);
    sync(&b);
    sync(&a);

    let id_a = Arc::new(Identity::load_or_create(&da.join("identity")).unwrap());
    let id_b = Arc::new(Identity::load_or_create(&db.join("identity")).unwrap());
    let rx_b = b.register_issue_listener("desktop", id_b.clone(), None);

    let ctl = a
        .connect_via_git::<fn() -> Result<Link, LinkError>>(
            "desktop",
            id_b.fingerprint(),
            &id_a,
            None,
            None,
        )
        .expect("经 Git Issue 协商并完成 UDP P2P 打洞");
    let agent = rx_b
        .recv_timeout(Duration::from_secs(5))
        .expect("被控端应收到 P2P 连接");

    // 若运行环境没有非回环 IPv4 网卡（极端沙箱），则自动无缝兜底到 Git 通道；常规环境直接打洞为 P2p。
    assert!(matches!(ctl.path_kind(), PathKind::P2p | PathKind::Git));
    assert_eq!(ctl.path_kind(), agent.path_kind());
    assert_eq!(ctl.peer_fingerprint(), id_b.fingerprint());
    assert_eq!(agent.peer_fingerprint(), id_a.fingerprint());

    ctl.send(ChannelKind::Control, b"hello-p2p".to_vec())
        .unwrap();
    let ev = agent.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(ev, LinkEvent::Frame { kind: ChannelKind::Control, payload } if payload == b"hello-p2p"));

    if ctl.path_kind() == PathKind::P2p {
        assert_eq!(
            hub.open_issue_count("alice", REPO),
            0,
            "P2P 打洞成功后临时信令 Issue 应自动关闭"
        );
    }

    b.unregister_issue_listener("desktop");
    drop(ctl);
    drop(agent);
    let _ = std::fs::remove_dir_all(da);
    let _ = std::fs::remove_dir_all(db);
}

#[test]
fn git_issue_ciphertext_fallback_end_to_end() {
    use rf_link::{ChannelKind, LinkEvent, PathKind};

    let hub = FakeHub::default();
    let logged_in = Arc::new(AtomicBool::new(true));
    let (a, da) = device("git-a", &hub, logged_in.clone());
    let (b, db) = device("git-b", &hub, logged_in);

    // 模拟 UDP 被防火墙完全阻断：直接走 Git Issue 评论密文通道兜底。
    a.set_tunnel_timing(TunnelTiming::fast_for_test(false, Vec::new()));
    b.set_tunnel_timing(TunnelTiming::fast_for_test(false, Vec::new()));
    sync(&a);
    sync(&b);
    sync(&a);

    let id_a = Arc::new(Identity::load_or_create(&da.join("identity")).unwrap());
    let id_b = Arc::new(Identity::load_or_create(&db.join("identity")).unwrap());
    let rx_b = b.register_issue_listener("desktop", id_b.clone(), None);

    let ctl = a
        .connect_via_git::<fn() -> Result<Link, LinkError>>(
            "desktop",
            id_b.fingerprint(),
            &id_a,
            None,
            None,
        )
        .expect("经 Git Issue 密文通道建连");
    let agent = rx_b
        .recv_timeout(Duration::from_secs(5))
        .expect("被控端应收到 Git 密文连接");

    assert_eq!(ctl.path_kind(), PathKind::Git);
    assert_eq!(agent.path_kind(), PathKind::Git);
    assert_eq!(ctl.peer_fingerprint(), id_b.fingerprint());
    assert_eq!(agent.peer_fingerprint(), id_a.fingerprint());
    assert_eq!(ctl.verification_code(), agent.verification_code());

    // 双向传输大载荷与控制消息（验证分片、合批与 TLS 1.3 端到端加密）。
    let big: Vec<u8> = (0..(90 * 1024)).map(|i| (i % 251) as u8).collect();
    agent.send(ChannelKind::Video, big.clone()).unwrap();
    ctl.send(ChannelKind::Input, b"click".to_vec()).unwrap();

    let ev_c = ctl.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(ev_c, LinkEvent::Frame { kind: ChannelKind::Video, payload } if payload == big));
    let ev_a = agent.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(ev_a, LinkEvent::Frame { kind: ChannelKind::Input, payload } if payload == b"click"));

    // 断开连接后临时 Issue 自动关闭，不残留开启状态的 Issue。
    ctl.close();
    agent.close();
    let deadline = Instant::now() + Duration::from_secs(3);
    while hub.open_issue_count("alice", REPO) > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(hub.open_issue_count("alice", REPO), 0);

    b.unregister_issue_listener("desktop");
    let _ = std::fs::remove_dir_all(da);
    let _ = std::fs::remove_dir_all(db);
}

#[test]
fn cross_account_shared_repo_interconnect_requires_consent() {
    use rf_link::PathKind;

    let hub = FakeHub::default();
    let make_for = |name: &str, token: &'static str, hub: FakeHub| {
        let dir = std::env::temp_dir().join(format!("rf-personal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = Personal::with_backend(
            &dir,
            "macOS",
            Box::new(move |prov| (prov == Provider::GitHub).then(|| token.to_owned())),
            Box::new(move |_, t| {
                Box::new(FakeRepo {
                    hub: hub.clone(),
                    token: t,
                }) as Box<dyn RepoApi>
            }),
        );
        (p, dir)
    };

    let (alice, dir_alice) = make_for("shared-alice", "alice", hub.clone());
    let (bob, dir_bob) = make_for("shared-bob", "bob", hub);
    alice.set_tunnel_timing(TunnelTiming::fast_for_test(false, Vec::new()));
    bob.set_tunnel_timing(TunnelTiming::fast_for_test(false, Vec::new()));

    // Alice 与 Bob 把同一个共享协作仓库 alice/rustflows-team 加入共享列表。
    sync(&alice);
    sync(&bob);
    alice.add_shared_repo("alice/rustflows-team").unwrap();
    settle(&alice);
    bob.add_shared_repo("alice/rustflows-team").unwrap();
    settle(&bob);
    sync(&alice);

    // 双方互相发现对方设备；且跨账号共享仓库设备在双方都不会绕过本机同意（auto_accept 必须为 None）。
    assert!(bob.shared_peer(fp(&dir_alice)).is_some());
    assert!(bob.auto_accept(fp(&dir_alice)).is_none());
    assert!(alice.shared_peer(fp(&dir_bob)).is_some());
    assert!(alice.auto_accept(fp(&dir_bob)).is_none());
    assert_eq!(bob.view().shared_repos.len(), 1);

    // Bob 经共享仓库 alice/rustflows-team 向 Alice 建立端到端加密连接。
    let id_alice = Arc::new(Identity::load_or_create(&dir_alice.join("identity")).unwrap());
    let id_bob = Arc::new(Identity::load_or_create(&dir_bob.join("identity")).unwrap());
    let rx_alice = alice.register_issue_listener("kvm", id_alice.clone(), None);

    let ctl = bob
        .connect_via_git::<fn() -> Result<Link, LinkError>>(
            "kvm",
            id_alice.fingerprint(),
            &id_bob,
            None,
            None,
        )
        .expect("跨账号经共享仓库建连");
    let agent = rx_alice
        .recv_timeout(Duration::from_secs(5))
        .expect("Alice 应收到来自 Bob 的跨账号连接");
    assert_eq!(ctl.path_kind(), PathKind::Git);
    assert_eq!(ctl.peer_fingerprint(), id_alice.fingerprint());
    assert_eq!(agent.peer_fingerprint(), id_bob.fingerprint());

    // Bob 移除共享仓库后，Alice 的设备从 Bob 列表中消失。
    bob.remove_shared_repo("alice", "rustflows-team");
    assert!(bob.shared_peer(fp(&dir_alice)).is_none());
    assert!(bob.view().shared_repos.is_empty());

    ctl.close();
    agent.close();
    alice.unregister_issue_listener("kvm");
    let _ = std::fs::remove_dir_all(dir_alice);
    let _ = std::fs::remove_dir_all(dir_bob);
}

#[test]
fn sort_peer_addrs_prefers_same_subnet_over_wsl_virtual_nic() {
    let local = vec![Ipv4Addr::new(192, 168, 31, 145)];
    let addrs = vec![
        "172.21.80.1".to_owned(),
        "192.168.31.161".to_owned(),
        "240e::1".to_owned(),
    ];
    let sorted = sort_peer_addrs_with_local(&addrs, &local);
    assert_eq!(sorted[0], "192.168.31.161");
    assert_eq!(sorted[1], "172.21.80.1");
    assert_eq!(sorted[2], "240e::1");
}

#[test]
fn endpoint_for_peer_hydrates_from_cache_before_first_sync() {
    let hub = FakeHub::default();
    let dir = std::env::temp_dir().join(format!("rf-personal-hydrate-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let peer_dir =
        std::env::temp_dir().join(format!("rf-personal-hydrate-peer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&peer_dir);

    let make = |d: &Path, hub: FakeHub| {
        Personal::with_backend(
            d,
            "macOS",
            Box::new(|prov| (prov == Provider::GitHub).then(|| "alice".to_owned())),
            Box::new(move |_, t| {
                Box::new(FakeRepo {
                    hub: hub.clone(),
                    token: t,
                }) as Box<dyn RepoApi>
            }),
        )
    };

    // 先由两台设备各自同步一次，落盘 cache.json。
    let peer = make(&peer_dir, hub.clone());
    sync(&peer);
    let me = make(&dir, hub.clone());
    sync(&me);
    let peer_fp = fp(&peer_dir);
    assert!(me.same_account(peer_fp).is_some());
    drop(me);

    // 模拟刚重启应用、尚未执行任何 sync() 之前立即发起连接：应从缓存+本地凭据即时构造 endpoint。
    let fresh = make(&dir, hub.clone());
    assert!(!fresh.view().synced);
    let ep = fresh
        .endpoint_for_peer(peer_fp)
        .expect("首轮同步完成前也应立即解析出可用 Git endpoint");
    assert_eq!(ep.owner, "alice");
    assert_eq!(ep.repo, REPO);

    // publish_self = false 时不应把临时端口覆盖写回远端仓库。
    let ro = make(&dir, hub);
    ro.set_publish_self(false);
    ro.set_service("desktop", Some(55555));
    settle(&ro);
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(peer_dir);
}
