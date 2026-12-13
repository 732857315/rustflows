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
