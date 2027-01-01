//! 控制端发起连接：补全默认端口，先尝试直连地址，失败时自动经零信任密文中继回退。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use rf_link::{Fingerprint, Identity, Link, LinkError, RelayService, Waker};
use rf_route::{
    AuthStrength, CandidateState, CryptoProfile, DeviceId, MigrationDecision, MigrationError,
    MigrationGuard, PathCandidate, PathId, PathKind as RoutePathKind, PathMetrics, PathRouter,
    PathSecurity, RouteError, RoutePolicy, RouteStatus, RouteUpdate, RouterConfig,
    SecurityContext, SessionId, TickReport, Workload,
};

/// 有中继兜底时，每个局域网直连候选的快速尝试超时。
const DIRECT_FAST_TIMEOUT: Duration = Duration::from_millis(1200);
/// Happy-Eyeballs 错峰等待：首选局域网地址先拨号 150ms，避免同局域网多网卡同时向被控端发起重复竞争连接。
const HAPPY_EYEBALLS_STAGGER: Duration = Duration::from_millis(150);
/// 进程内失败冷却表上限，避免长驻进程无限积累条目。
const MAX_COOLDOWN_ENTRIES: usize = 256;

static FAILED_TARGETS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();

fn target_failure_cooldown() -> Duration {
    Duration::from_millis(RouterConfig::default().failure_cooldown_ms)
}

fn cooldown_map() -> MutexGuard<'static, HashMap<String, Instant>> {
    let mutex = FAILED_TARGETS.get_or_init(|| Mutex::new(HashMap::new()));
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

fn prune_cooldowns(map: &mut HashMap<String, Instant>, now: Instant) {
    let cooldown = target_failure_cooldown();
    map.retain(|_, failed_at| now.saturating_duration_since(*failed_at) < cooldown);
}

fn record_target_failure(target: &str) {
    let now = Instant::now();
    let mut map = cooldown_map();
    prune_cooldowns(&mut map, now);
    if map.len() >= MAX_COOLDOWN_ENTRIES
        && !map.contains_key(target)
        && let Some(oldest) = map
            .iter()
            .min_by_key(|(_, failed_at)| **failed_at)
            .map(|(k, _)| k.clone())
    {
        map.remove(&oldest);
    }
    map.insert(target.to_owned(), now);
}

fn record_target_success(target: &str) {
    let mut map = cooldown_map();
    map.remove(target);
}

/// 切换网络接口或 IP 变化后清空历史失败冷却表，避免新网络下的可用候选地址被旧记录降权。
pub fn clear_target_cooldowns() {
    let mut map = cooldown_map();
    map.clear();
}

fn demote_cooled_down(targets: &mut Vec<String>) {
    if targets.len() <= 1 {
        return;
    }
    let now = Instant::now();
    let mut map = cooldown_map();
    prune_cooldowns(&mut map, now);
    if map.is_empty() {
        return;
    }
    let mut healthy = Vec::with_capacity(targets.len());
    let mut cooled = Vec::new();
    for target in targets.drain(..) {
        if map.contains_key(&target) {
            cooled.push(target);
        } else {
            healthy.push(target);
        }
    }
    healthy.extend(cooled);
    *targets = healthy;
}

/// 经 `rf-route` 策略筛选与评分排序后的建连计划。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoutePlan {
    /// 按优先级排序、已去重且符合路由策略的直连目标地址。
    pub direct_targets: Vec<String>,
    /// 策略是否允许回退到密文中继。
    pub allow_relay: bool,
    /// 策略是否允许回退到 Git 跨网连接器。
    pub allow_git: bool,
}

enum PlannedEntry {
    Direct(String),
    Relay,
    Git,
}

fn baseline_metrics(
    rtt_ms: u32,
    jitter_ms: u32,
    loss_bp: u16,
    bandwidth_kbps: u64,
    cost: u32,
) -> PathMetrics {
    PathMetrics::new(rtt_ms, jitter_ms, loss_bp.min(10_000), bandwidth_kbps, cost)
        .unwrap_or_else(|_| PathMetrics::zero())
}

fn classify_direct_target(target: &str) -> (RoutePathKind, PathMetrics) {
    let ip = target
        .parse::<SocketAddr>()
        .map(|addr| addr.ip())
        .ok()
        .or_else(|| {
            let bare = target
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(target);
            bare.parse::<IpAddr>().ok()
        });
    match ip {
        Some(IpAddr::V4(v4)) if v4.is_loopback() => {
            (RoutePathKind::Lan, baseline_metrics(1, 0, 0, 200_000, 1))
        }
        Some(IpAddr::V6(v6)) if v6.is_loopback() => {
            (RoutePathKind::Lan, baseline_metrics(1, 0, 0, 200_000, 1))
        }
        Some(IpAddr::V4(v4)) if v4.is_private() || v4.is_link_local() => {
            (RoutePathKind::Lan, baseline_metrics(5, 2, 0, 180_000, 5))
        }
        Some(IpAddr::V6(v6)) if v6.is_unique_local() || v6.is_unicast_link_local() => {
            (RoutePathKind::Lan, baseline_metrics(10, 4, 0, 160_000, 10))
        }
        Some(IpAddr::V4(_)) => (
            RoutePathKind::P2p,
            baseline_metrics(40, 10, 10, 120_000, 30),
        ),
        Some(IpAddr::V6(_)) => (
            RoutePathKind::P2p,
            baseline_metrics(60, 15, 20, 100_000, 40),
        ),
        None => (
            RoutePathKind::Tcp,
            baseline_metrics(90, 20, 50, 80_000, 60),
        ),
    }
}

/// 基于 `rf-route` 的 [`PathRouter`] 对候选目标去重、分类、按策略过滤并按工作负载评分排序。
pub fn plan_targets(
    targets: &[String],
    has_relay: bool,
    has_git: bool,
    policy: &RoutePolicy,
    workload: Workload,
) -> RoutePlan {
    let mut seen = HashSet::with_capacity(targets.len());
    let mut unique = Vec::with_capacity(targets.len());
    for raw in targets {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && seen.insert(trimmed) {
            unique.push(trimmed.to_owned());
        }
    }

    let Ok(session_id) = SessionId::new(1) else {
        return RoutePlan {
            direct_targets: Vec::new(),
            allow_relay: false,
            allow_git: false,
        };
    };
    let device = DeviceId([1; 16]);
    let context = SecurityContext::new(device, CryptoProfile::Intl, AuthStrength::Mutual);
    let security = PathSecurity::secure(device, CryptoProfile::Intl, AuthStrength::Mutual);
    let mut config = RouterConfig::default();
    config.max_candidates = config
        .max_candidates
        .max(unique.len().saturating_add(usize::from(has_relay) + usize::from(has_git)));
    let mut router = PathRouter::new(session_id, context, policy.clone(), workload, config);

    let mut entries = BTreeMap::new();
    let mut next_id = 1u64;
    let mut register = |kind: RoutePathKind, metrics: PathMetrics, entry: PlannedEntry| {
        let Ok(id) = PathId::new(next_id) else {
            return;
        };
        next_id = next_id.saturating_add(1);
        let candidate = PathCandidate::new(id, kind, security, None).with_metrics(metrics);
        if router.add_candidate(candidate).is_ok()
            && router.start_probe(id).is_ok()
            && router.report_probe(id, true, 0).is_ok()
        {
            entries.insert(id, entry);
        }
    };

    for addr in unique {
        let (kind, metrics) = classify_direct_target(&addr);
        register(kind, metrics, PlannedEntry::Direct(addr));
    }
    if has_relay {
        register(
            RoutePathKind::Relay,
            baseline_metrics(150, 30, 100, 40_000, 120).with_relay_load(32),
            PlannedEntry::Relay,
        );
    }
    if has_git {
        register(
            RoutePathKind::Relay,
            baseline_metrics(500, 100, 200, 2_000, 400).with_relay_load(128),
            PlannedEntry::Git,
        );
    }

    let mut direct_targets = Vec::new();
    let mut allow_relay = false;
    let mut allow_git = false;

    let mut update = router.select(0).ok();
    while let Some(active_id) = update.and_then(RouteUpdate::active) {
        if let Some(entry) = entries.remove(&active_id) {
            match entry {
                PlannedEntry::Direct(addr) => direct_targets.push(addr),
                PlannedEntry::Relay => allow_relay = true,
                PlannedEntry::Git => allow_git = true,
            }
        }
        update = router.fail_path(active_id, 0).ok();
    }

    RoutePlan {
        direct_targets,
        allow_relay,
        allow_git,
    }
}

/// 跨会话的有状态多路径路由器，封装 [`PathRouter`] 的迟滞/冷却调度与 [`MigrationGuard`] 的安全降级校验。
#[derive(Debug)]
pub struct SessionRouter {
    router: PathRouter,
}

impl SessionRouter {
    /// 创建新的会话路由器。
    pub fn new(
        session_id: SessionId,
        security: SecurityContext,
        policy: RoutePolicy,
        workload: Workload,
        config: RouterConfig,
    ) -> Self {
        Self {
            router: PathRouter::new(session_id, security, policy, workload, config),
        }
    }

    /// 返回当前会话的安全上下文。
    pub const fn security(&self) -> SecurityContext {
        self.router.context()
    }

    /// 返回当前活跃路径。
    pub const fn active(&self) -> Option<PathId> {
        self.router.active()
    }

    /// 返回当前热备路径。
    pub const fn standby(&self) -> Option<PathId> {
        self.router.standby()
    }

    /// 返回当前路由状态（活跃与热备路径）。
    pub const fn status(&self) -> RouteStatus {
        self.router.status()
    }

    /// 注册一条候选路径（路径 ID 由 `candidate` 自身携带）。
    pub fn register_candidate(&mut self, candidate: PathCandidate) -> Result<(), RouteError> {
        self.router.add_candidate(candidate)
    }

    /// 启动候选路径探测。
    pub fn start_probe(&mut self, id: PathId) -> Result<(), RouteError> {
        self.router.start_probe(id)
    }

    /// 上报候选路径探测结果。
    pub fn report_probe(
        &mut self,
        id: PathId,
        success: bool,
        now_ms: u64,
    ) -> Result<(), RouteError> {
        self.router.report_probe(id, success, now_ms)
    }

    /// 记录一次 RTT 观测；若路径刚注册、正在探测或已过冷却期复活，则同步标记其探测通过。
    pub fn record_rtt(&mut self, id: PathId, rtt_ms: u32, now_ms: u64) -> Result<(), RouteError> {
        self.router.tick(now_ms);
        let (state, probe_passed, current) = {
            let candidate = self
                .router
                .candidate(id)
                .ok_or(RouteError::UnknownPath(id))?;
            (
                candidate.state(),
                candidate.probe_passed(),
                candidate.metrics(),
            )
        };
        let updated = PathMetrics::new(
            rtt_ms,
            current.jitter_ms(),
            current.loss_bp(),
            current.bandwidth_kbps(),
            current.cost(),
        )
        .map(|m| m.with_relay_load(current.relay_load()))
        .unwrap_or(current);
        self.router.update_metrics(id, updated)?;
        match state {
            CandidateState::Candidate if !probe_passed => {
                self.router.start_probe(id)?;
                self.router.report_probe(id, true, now_ms)?;
            }
            CandidateState::Probing => {
                self.router.report_probe(id, true, now_ms)?;
            }
            CandidateState::Candidate
            | CandidateState::Active
            | CandidateState::Standby
            | CandidateState::Failed
            | CandidateState::Expired => {}
        }
        Ok(())
    }

    /// 记录路径故障并立即触发重选（同时使故障路径进入冷却期）。
    pub fn record_failure(&mut self, id: PathId, now_ms: u64) -> Result<RouteUpdate, RouteError> {
        self.router.fail_path(id, now_ms)
    }

    /// 推进候选过期与故障冷却状态机。
    pub fn tick(&mut self, now_ms: u64) -> TickReport {
        self.router.tick(now_ms)
    }

    /// 按当前策略、评分与迟滞参数选择活跃/热备路径。
    pub fn select(&mut self, now_ms: u64) -> Result<RouteUpdate, RouteError> {
        self.router.select(now_ms)
    }

    /// 校验从当前会话安全上下文迁移到目标路径安全属性是否允许，拒绝明文、未认证、
    /// 设备身份变更、密码套件变更或认证强度降级。
    pub fn check_migration(
        &self,
        target: &PathSecurity,
    ) -> Result<MigrationDecision, MigrationError> {
        let current = self.router.context();
        MigrationGuard::evaluate(&current, target)?;
        Ok(MigrationGuard::decide(&current, target))
    }
}

/// 经中继连接的兜底目标。
#[derive(Clone)]
pub struct RelayTarget {
    /// 中继地址（含端口）。
    pub addr: String,
    /// 目标服务类型。
    pub service: RelayService,
    /// 可选访问口令。
    pub token: Option<String>,
}

impl std::fmt::Debug for RelayTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelayTarget")
            .field("addr", &self.addr)
            .field("service", &self.service)
            .field("has_token", &self.token.is_some())
            .finish()
    }
}

/// 由上层注入的 Git Issue 跨网连接器（先尝试 STUN + UDP P2P 打洞，再尝试可选中继，最终兜底 Git 密文通道）。
pub type GitConnector = Box<
    dyn FnOnce(Arc<Identity>, Fingerprint, Option<Waker>, Option<RelayTarget>) -> Result<Link, LinkError>
        + Send,
>;

/// 拼接主机地址与端口，自动为裸 IPv6 地址加方括号。
pub fn format_host_port(host: &str, port: u16) -> Option<String> {
    let h = host.trim();
    if h.is_empty() {
        return None;
    }
    if h.starts_with('[') {
        if h.ends_with(']') {
            Some(format!("{h}:{port}"))
        } else {
            Some(h.to_owned())
        }
    } else if h.contains(':') {
        Some(format!("[{h}]:{port}"))
    } else {
        Some(format!("{h}:{port}"))
    }
}

/// 补全默认端口；空地址返回 None。支持 IPv4、主机名和 IPv6（带或不带方括号）。
pub fn normalize_addr(input: &str, default_port: u16) -> Option<String> {
    let addr = input.trim();
    if addr.is_empty() {
        return None;
    }
    // 不带端口的 IPv4/主机名，或带方括号的 IPv6。
    if !addr.contains(':') || addr.ends_with(']') {
        return Some(format!("{addr}:{default_port}"));
    }
    // 不带方括号的 IPv6。
    if addr.matches(':').count() > 1 && !addr.starts_with('[') {
        return Some(format!("[{addr}]:{default_port}"));
    }
    Some(addr.to_owned())
}

/// 正在建立的连接。
#[derive(Debug)]
pub struct Connecting {
    /// 结果。
    pub rx: Receiver<Result<Link, LinkError>>,
    /// 连接的地址（按 IP 连接时用于记住设备；连接账号中的设备时为空）。
    pub addr: String,
}

/// 在后台线程中依次尝试直连地址，第一个成功的即为结果。`expected` 为对方的公钥指纹
/// （已知设备）；为 None 时首次连接，双方核对验证码。
pub fn connect_in_background(
    targets: Vec<String>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    connect_with_relay(targets, None, identity, expected, waker, remember_as)
}

/// 优先尝试局域网/直连地址；全部失败且提供了中继与目标指纹时，自动改走零信任密文中继。
pub fn connect_with_relay(
    targets: Vec<String>,
    relay: Option<RelayTarget>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    connect_smart(targets, relay, None, identity, expected, waker, remember_as)
}

fn try_direct_targets(
    targets: &[String],
    has_fallback: bool,
    identity: &Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: &Option<Waker>,
) -> Result<Link, LinkError> {
    if targets.is_empty() {
        return Err(LinkError::Closed);
    }
    if targets.len() == 1 {
        let t = &targets[0];
        let res = if has_fallback {
            rf_link::connect_with_timeout(
                t,
                DIRECT_FAST_TIMEOUT,
                identity,
                expected,
                waker.clone(),
            )
        } else {
            rf_link::connect(t, identity, expected, waker.clone())
        };
        match &res {
            Ok(_) => record_target_success(t),
            Err(_) => record_target_failure(t),
        }
        return res;
    }
    // Happy-Eyeballs 错峰竞速：先拨最高优先级地址（同网段局域网 IPv4），在 150ms 内成功则不再拨次选地址，
    // 彻底消除多网卡/双栈同时完成 TLS 握手与被控端单连接槽竞争的问题；若首选失败或较慢再并发竞速其余地址。
    let (rtx, rrx) = mpsc::channel();
    let won = Arc::new(AtomicBool::new(false));
    let spawn_dial = |target: String,
                      id: Arc<Identity>,
                      w: Option<Waker>,
                      tx: mpsc::Sender<Result<Link, LinkError>>,
                      won: Arc<AtomicBool>| {
        let _ = thread::Builder::new()
            .name("rf-dial".to_owned())
            .spawn(move || {
                if won.load(Ordering::Acquire) {
                    return;
                }
                let res = if has_fallback {
                    rf_link::connect_with_timeout(
                        &target,
                        DIRECT_FAST_TIMEOUT,
                        &id,
                        expected,
                        w,
                    )
                } else {
                    rf_link::connect(&target, &id, expected, w)
                };
                match res {
                    Ok(link) => {
                        record_target_success(&target);
                        if won.swap(true, Ordering::AcqRel) {
                            // 已有其他候选地址胜出，立即关闭本条多余连接。
                            link.close();
                        } else if tx.send(Ok(link)).is_err() {
                            // 接收端已放弃。
                        }
                    }
                    Err(e) => {
                        record_target_failure(&target);
                        if !won.load(Ordering::Acquire) {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
            });
    };

    let count = targets.len().min(6);
    spawn_dial(
        targets[0].clone(),
        identity.clone(),
        waker.clone(),
        rtx.clone(),
        won.clone(),
    );
    let mut last_err = LinkError::Closed;
    let mut received = 0usize;
    match rrx.recv_timeout(HAPPY_EYEBALLS_STAGGER) {
        Ok(Ok(link)) => return Ok(link),
        Ok(Err(e)) => {
            last_err = e;
            received += 1;
        }
        Err(RecvTimeoutError::Timeout) => {}
        Err(RecvTimeoutError::Disconnected) => return Err(last_err),
    }
    for t in targets.iter().skip(1).take(count - 1) {
        spawn_dial(
            t.clone(),
            identity.clone(),
            waker.clone(),
            rtx.clone(),
            won.clone(),
        );
    }
    drop(rtx);
    while received < count {
        match rrx.recv() {
            Ok(Ok(link)) => return Ok(link),
            Ok(Err(e)) => {
                last_err = e;
                received += 1;
            }
            Err(_) => break,
        }
    }
    Err(last_err)
}

/// 智能跨网建连：
/// 1. 局域网 IPv4 / VPN / 公网 IPv6 并发直连竞速；
/// 2. Git Issue 信令 + STUN + UDP P2P 打洞（优先于中继与 Git 兜底）；
/// 3. 已配置的零信任密文中继；
/// 4. Git Issue 评论端到端密文通道终极兜底。
pub fn connect_smart(
    targets: Vec<String>,
    relay: Option<RelayTarget>,
    git_connector: Option<GitConnector>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
) -> std::io::Result<Connecting> {
    connect_smart_with_policy(
        targets,
        relay,
        git_connector,
        identity,
        expected,
        waker,
        remember_as,
        RoutePolicy::default(),
    )
}

/// 按指定 [`RoutePolicy`] 执行智能跨网建连：先由 [`plan_targets`] 排序与过滤候选，
/// 并将近期失败的目标在冷却期内降权靠后；策略禁止中继或 Git 时直接跳过对应兜底。
#[allow(clippy::too_many_arguments)]
pub fn connect_smart_with_policy(
    targets: Vec<String>,
    relay: Option<RelayTarget>,
    git_connector: Option<GitConnector>,
    identity: Arc<Identity>,
    expected: Option<Fingerprint>,
    waker: Option<Waker>,
    remember_as: String,
    policy: RoutePolicy,
) -> std::io::Result<Connecting> {
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("rf-session-connect".to_owned())
        .spawn(move || {
            let mut plan = plan_targets(
                &targets,
                relay.is_some(),
                git_connector.is_some(),
                &policy,
                Workload::Desktop,
            );
            demote_cooled_down(&mut plan.direct_targets);
            let allow_lan = match policy.mode() {
                rf_route::PathMode::DirectOnly => true,
                rf_route::PathMode::RelayOnly => false,
                rf_route::PathMode::AllowedKinds(kinds) => kinds.contains(RoutePathKind::Lan),
            };
            let usb_target = if allow_lan {
                expected
                    .and_then(crate::usb_adb::local_addr_for)
                    .map(|usb| usb.to_string())
            } else {
                None
            };
            let relay = if plan.allow_relay { relay } else { None };
            let git_connector = if plan.allow_git { git_connector } else { None };
            let has_fallback = (relay.is_some() || git_connector.is_some()) && expected.is_some();

            // 连接优先级：
            // 1. USB ADB 本地直连（插线时 <2ms，完全不受 VPN / 路由器影响）；
            // 2. Wi-Fi 局域网反向驻留通道（RFLR，拔掉 USB 且手机/头显开着全局 Clash TUN VPN 仍 ~15ms 满速直连）；
            // 3. 局域网/公网直连 TCP + UDP 反向敲门（RFRK）；
            // 4. Git Issue 信令（含 rcand 反向 TCP / STUN UDP P2P / 密文中继 / Git 密文通道）；
            // 5. 独立密文中继（彻底解耦于 Git：无 Git 账号、账号发现关闭、Git 信令失败/超时或自定义 GitConnector
            //    未执行中继时，仍必须独立尝试在线中继）。
            // 安全不变量：任意阶段返回 FingerprintMismatch 立即中止，绝不降级到其他通道！
            let mut result = Err(LinkError::Closed);
            let mut direct_diag: Option<String> = None;
            let mut git_diag: Option<String> = None;
            let mut relay_diag: Option<String> = None;

            if let Some(ref usb_s) = usb_target {
                result = rf_link::connect_with_timeout(
                    usb_s,
                    DIRECT_FAST_TIMEOUT,
                    &identity,
                    expected,
                    waker.clone(),
                );
            }
            if matches!(result, Err(LinkError::FingerprintMismatch)) {
                let _ = tx.send(result);
                if let Some(w) = waker {
                    w();
                }
                return;
            }
            if result.is_err()
                && allow_lan
                && let Some(fp) = expected
                && rf_link::dock::is_docked(fp)
            {
                result = rf_link::dock::take_docked_link(fp, &identity, waker.clone());
            }
            if matches!(result, Err(LinkError::FingerprintMismatch)) {
                let _ = tx.send(result);
                if let Some(w) = waker {
                    w();
                }
                return;
            }
            if result.is_err() && !plan.direct_targets.is_empty() {
                result = try_direct_targets(
                    &plan.direct_targets,
                    has_fallback,
                    &identity,
                    expected,
                    &waker,
                );
                if let Err(ref e) = result {
                    if matches!(e, LinkError::FingerprintMismatch) {
                        let _ = tx.send(result);
                        if let Some(w) = waker {
                            w();
                        }
                        return;
                    }
                    direct_diag = Some(e.to_string());
                }
            }
            if result.is_err()
                && let Some(target_fp) = expected
            {
                let mut relay_already_tried = false;
                if let Some(git_fn) = git_connector {
                    let relay_for_git = relay.clone();
                    match git_fn(identity.clone(), target_fp, waker.clone(), relay_for_git) {
                        Ok(link) => {
                            result = Ok(link);
                        }
                        Err(LinkError::FingerprintMismatch) => {
                            let _ = tx.send(Err(LinkError::FingerprintMismatch));
                            if let Some(w) = waker {
                                w();
                            }
                            return;
                        }
                        Err(e) => {
                            let msg = e.to_string();
                            if msg.contains("密文中继") {
                                relay_already_tried = true;
                            }
                            git_diag = Some(msg);
                            result = Err(e);
                        }
                    }
                }
                if result.is_err()
                    && !relay_already_tried
                    && let Some(r) = relay
                {
                    match rf_link::connect_via_relay(
                        &r.addr,
                        target_fp,
                        r.service,
                        r.token.as_deref(),
                        &identity,
                        waker.clone(),
                    ) {
                        Ok(link) => {
                            result = Ok(link);
                        }
                        Err(LinkError::FingerprintMismatch) => {
                            let _ = tx.send(Err(LinkError::FingerprintMismatch));
                            if let Some(w) = waker {
                                w();
                            }
                            return;
                        }
                        Err(e) => {
                            relay_diag = Some(format!("中继 {} 失败（{e}）", r.addr));
                            result = Err(e);
                        }
                    }
                }
                if result.is_err() && !matches!(result, Err(LinkError::FingerprintMismatch)) {
                    let mut parts = Vec::new();
                    if let Some(d) = direct_diag {
                        parts.push(format!("直连：{d}"));
                    }
                    if let Some(g) = git_diag {
                        parts.push(format!("跨网打洞/Git：{g}"));
                    }
                    if let Some(r) = relay_diag {
                        parts.push(r);
                    }
                    if parts.is_empty() {
                        parts.push("未发现可用的直连地址、Git 跨网账号或中继服务器".to_owned());
                    }
                    result = Err(LinkError::Relay(format!(
                        "无法建立连接（{}）。建议：确认对方在线并开启共享；同局域网请放行防火墙，跨网请登录同账号 Git 用于 P2P 打洞或在设置中配置可互通的中继服务器。",
                        parts.join("；")
                    )));
                }
            }
            let _ = tx.send(result);
            if let Some(w) = waker {
                w();
            }
        })?;
    Ok(Connecting {
        rx,
        addr: remember_as,
    })
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use rf_link::{PathKind, RelayConfig, RelayServer, RelayStandby};

    use super::*;

    #[test]
    fn address_gets_default_port() {
        let n = |s| normalize_addr(s, 47801);
        assert_eq!(n(" 192.168.1.20 ").as_deref(), Some("192.168.1.20:47801"));
        assert_eq!(n("192.168.1.20:9000").as_deref(), Some("192.168.1.20:9000"));
        assert_eq!(n("mac-mini.local").as_deref(), Some("mac-mini.local:47801"));
        assert_eq!(n("fe80::1").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]").as_deref(), Some("[fe80::1]:47801"));
        assert_eq!(n("[fe80::1]:9000").as_deref(), Some("[fe80::1]:9000"));
        assert_eq!(n("  "), None);
    }

    #[test]
    fn unreachable_direct_falls_back_to_relay() {
        let relay = RelayServer::start(RelayConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..RelayConfig::default()
        })
        .unwrap();
        let relay_addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Arc::new(Identity::generate().unwrap());
        let (tx, rx) = mpsc::channel();
        let standby = RelayStandby::start(
            relay_addr.clone(),
            RelayService::Desktop,
            None,
            agent_id.clone(),
            tx,
            None,
        )
        .unwrap();
        for _ in 0..100 {
            if standby.is_connected() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(standby.is_connected());

        // 127.0.0.1:1 立即连接拒绝，应自动回退到中继并完成端到端认证。
        let connecting = connect_with_relay(
            vec!["127.0.0.1:1".to_owned()],
            Some(RelayTarget {
                addr: relay_addr,
                service: RelayService::Desktop,
                token: None,
            }),
            ctl_id.clone(),
            Some(agent_id.fingerprint()),
            None,
            String::new(),
        )
        .unwrap();
        let ctl = connecting.rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(ctl.path_kind(), PathKind::Relay);
        assert_eq!(ctl.peer_fingerprint(), agent_id.fingerprint());
        assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());
    }

    #[test]
    fn plan_orders_lan_before_wan_and_deduplicates() {
        let input = vec![
            "mac-mini.local:47801".to_owned(),
            "[2606:4700:4700::1111]:47801".to_owned(),
            "203.0.113.10:47801".to_owned(),
            "[fd00::42]:47801".to_owned(),
            " 192.168.1.20:47801 ".to_owned(),
            "127.0.0.1:47801".to_owned(),
            "192.168.1.20:47801".to_owned(),
            "203.0.113.10:47801".to_owned(),
            "   ".to_owned(),
        ];
        let expected = vec![
            "127.0.0.1:47801".to_owned(),
            "192.168.1.20:47801".to_owned(),
            "[fd00::42]:47801".to_owned(),
            "203.0.113.10:47801".to_owned(),
            "[2606:4700:4700::1111]:47801".to_owned(),
            "mac-mini.local:47801".to_owned(),
        ];
        let workloads = [
            Workload::Desktop,
            Workload::Kvm,
            Workload::Ssh,
            Workload::Grid,
            Workload::File,
            Workload::Audio,
        ];
        for workload in workloads {
            let plan = plan_targets(&input, true, true, &RoutePolicy::default(), workload);
            assert_eq!(plan.direct_targets, expected, "workload={workload:?}");
            assert!(plan.allow_relay);
            assert!(plan.allow_git);
        }

        let relay_only = plan_targets(&input, true, false, &RoutePolicy::relay_only(), Workload::Ssh);
        assert!(relay_only.direct_targets.is_empty());
        assert!(relay_only.allow_relay);
        assert!(!relay_only.allow_git);
    }

    #[test]
    fn direct_only_policy_blocks_relay_and_git() {
        let plan = plan_targets(
            &["192.168.1.10:47801".to_owned()],
            true,
            true,
            &RoutePolicy::direct_only(),
            Workload::Desktop,
        );
        assert_eq!(plan.direct_targets, vec!["192.168.1.10:47801".to_owned()]);
        assert!(!plan.allow_relay);
        assert!(!plan.allow_git);

        let ctl_id = Arc::new(Identity::generate().unwrap());
        let peer_id = Arc::new(Identity::generate().unwrap());
        let git_called = Arc::new(AtomicBool::new(false));
        let git_called_flag = git_called.clone();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let relay_addr = listener.local_addr().unwrap().to_string();

        let connecting = connect_smart_with_policy(
            vec!["127.0.0.1:1".to_owned()],
            Some(RelayTarget {
                addr: relay_addr.clone(),
                service: RelayService::Desktop,
                token: None,
            }),
            Some(Box::new(move |_, _, _, _| {
                git_called_flag.store(true, Ordering::SeqCst);
                Err(LinkError::Closed)
            })),
            ctl_id.clone(),
            Some(peer_id.fingerprint()),
            None,
            String::new(),
            RoutePolicy::direct_only(),
        )
        .unwrap();
        let res = connecting.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(res.is_err());
        assert!(!git_called.load(Ordering::SeqCst));

        // 即使不提供 Git 连接器，也不能拨号中继监听端口。
        let connecting = connect_smart_with_policy(
            vec!["127.0.0.1:1".to_owned()],
            Some(RelayTarget {
                addr: relay_addr,
                service: RelayService::Desktop,
                token: None,
            }),
            None,
            ctl_id,
            Some(peer_id.fingerprint()),
            None,
            String::new(),
            RoutePolicy::direct_only(),
        )
        .unwrap();
        let res = connecting.rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(res.is_err());
        assert!(matches!(
            listener.accept(),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
        ));
    }

    #[test]
    fn session_router_hysteresis_and_failure_cooldown() {
        use rf_route::RouteReason;

        let device = DeviceId([7; 16]);
        let security = SecurityContext::new(device, CryptoProfile::Intl, AuthStrength::Mutual);
        let path_sec = PathSecurity::secure(device, CryptoProfile::Intl, AuthStrength::Mutual);
        let config = RouterConfig {
            min_dwell_ms: 1_000,
            switch_margin: 80,
            failure_cooldown_ms: 5_000,
            max_candidates: 8,
        };
        let mut router = SessionRouter::new(
            SessionId::new(1).unwrap(),
            security,
            RoutePolicy::all_paths(),
            Workload::Desktop,
            config,
        );
        let p1 = PathId::new(1).unwrap();
        let p2 = PathId::new(2).unwrap();
        router
            .register_candidate(
                PathCandidate::new(p1, RoutePathKind::Lan, path_sec, None)
                    .with_metrics(PathMetrics::new(20, 2, 0, 100_000, 1).unwrap()),
            )
            .unwrap();
        router
            .register_candidate(
                PathCandidate::new(p2, RoutePathKind::P2p, path_sec, None)
                    .with_metrics(PathMetrics::new(10, 2, 0, 100_000, 1).unwrap()),
            )
            .unwrap();

        router.record_rtt(p1, 20, 0).unwrap();
        assert_eq!(router.select(0).unwrap().active(), Some(p1));

        // 略优的候选在最短驻留期与迟滞阈值内不会触发切换。
        router.record_rtt(p2, 10, 100).unwrap();
        assert!(matches!(router.select(100).unwrap(), RouteUpdate::Unchanged(_)));
        assert!(matches!(router.select(1_100).unwrap(), RouteUpdate::Unchanged(_)));

        // 驻留期已过且分差超过 switch_margin，切换到 p2。
        router.record_rtt(p1, 900, 1_200).unwrap();
        router.record_rtt(p2, 1, 1_200).unwrap();
        let switched = router.select(1_200).unwrap();
        let decision = switched.decision().unwrap();
        assert_eq!(decision.selected, p2);
        assert_eq!(decision.reason, RouteReason::BetterScore);

        // 刚切换后在 min_dwell_ms 内即使 p1 变优也不抖动切回。
        router.record_rtt(p1, 1, 1_300).unwrap();
        router.record_rtt(p2, 900, 1_300).unwrap();
        assert!(matches!(router.select(1_300).unwrap(), RouteUpdate::Unchanged(_)));

        // 活跃路径 p2 故障立即切回 p1，并进入 5000ms 冷却期。
        router.record_rtt(p1, 900, 2_000).unwrap();
        let failed = router.record_failure(p2, 2_000).unwrap();
        assert_eq!(failed.decision().unwrap().selected, p1);
        assert_eq!(failed.decision().unwrap().reason, RouteReason::ActiveFailed);

        // 冷却期内即使收到 p2 的低 RTT 也不会复活切换。
        router.record_rtt(p2, 1, 6_999).unwrap();
        assert!(matches!(router.select(6_999).unwrap(), RouteUpdate::Unchanged(_)));
        assert_eq!(router.active(), Some(p1));

        // 冷却期届满后重新探测并通过，重新切回 p2。
        router.record_rtt(p2, 1, 7_000).unwrap();
        let recovered = router.select(7_000).unwrap();
        assert_eq!(recovered.active(), Some(p2));

        // 验证进程内冷却表在失败后降权、成功后恢复。
        let cooled_addr = "198.51.100.201:47899".to_owned();
        let healthy_addr = "198.51.100.202:47899".to_owned();
        record_target_success(&cooled_addr);
        record_target_success(&healthy_addr);
        record_target_failure(&cooled_addr);
        let mut ordered = vec![cooled_addr.clone(), healthy_addr.clone()];
        demote_cooled_down(&mut ordered);
        assert_eq!(ordered, vec![healthy_addr.clone(), cooled_addr.clone()]);
        record_target_success(&cooled_addr);
        let mut restored = vec![cooled_addr.clone(), healthy_addr.clone()];
        demote_cooled_down(&mut restored);
        assert_eq!(restored, vec![cooled_addr, healthy_addr]);
    }

    #[test]
    fn session_router_rejects_security_downgrade_migration() {
        let device = DeviceId([3; 16]);
        let security =
            SecurityContext::new(device, CryptoProfile::Intl, AuthStrength::MutualWithConsent);
        let router = SessionRouter::new(
            SessionId::new(2).unwrap(),
            security,
            RoutePolicy::default(),
            Workload::Kvm,
            RouterConfig::default(),
        );
        assert_eq!(router.security(), security);

        let same = PathSecurity::secure(device, CryptoProfile::Intl, AuthStrength::MutualWithConsent);
        assert_eq!(
            router.check_migration(&same),
            Ok(MigrationDecision { allowed: true })
        );

        let plaintext =
            PathSecurity::unencrypted(device, CryptoProfile::Intl, AuthStrength::MutualWithConsent);
        assert_eq!(router.check_migration(&plaintext), Err(MigrationError::Plaintext));

        let unauth = PathSecurity::unauthenticated(
            device,
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(router.check_migration(&unauth), Err(MigrationError::Unauthenticated));

        let other_device = PathSecurity::secure(
            DeviceId([4; 16]),
            CryptoProfile::Intl,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(
            router.check_migration(&other_device),
            Err(MigrationError::IdentityChanged)
        );

        let other_profile = PathSecurity::secure(
            device,
            CryptoProfile::CnTls13,
            AuthStrength::MutualWithConsent,
        );
        assert_eq!(
            router.check_migration(&other_profile),
            Err(MigrationError::ProfileChanged {
                current: CryptoProfile::Intl,
                target: CryptoProfile::CnTls13,
            })
        );

        let weaker_auth = PathSecurity::secure(device, CryptoProfile::Intl, AuthStrength::Mutual);
        assert_eq!(
            router.check_migration(&weaker_auth),
            Err(MigrationError::AuthWeakened {
                current: AuthStrength::MutualWithConsent,
                target: AuthStrength::Mutual,
            })
        );
    }

    #[test]
    fn connect_smart_uses_lan_reverse_dock_when_direct_unreachable() {
        let desktop_id = Arc::new(Identity::generate().unwrap());
        let quest_id = Arc::new(Identity::generate().unwrap());
        let quest_fp = quest_id.fingerprint();
        let listener = rf_link::Listener::bind("127.0.0.1:0".parse().unwrap(), &desktop_id).unwrap();
        let listen_addr = listener.local_addr().unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let quest_bg = quest_id.clone();
        let dock_thread = thread::spawn(move || {
            rf_link::dock::dock_connect_and_wait(listen_addr, &quest_bg, None, &stop_bg)
        });

        for _ in 0..100 {
            if rf_link::dock::is_docked(quest_fp) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(rf_link::dock::is_docked(quest_fp));

        // 目标直连地址不可达（127.0.0.1:1），且没有中继/Git：应通过局域网反向驻留通道直接完成 mTLS 直连。
        let connecting = connect_smart(
            vec!["127.0.0.1:1".to_owned()],
            None,
            None,
            desktop_id.clone(),
            Some(quest_fp),
            None,
            String::new(),
        )
        .unwrap();
        let desktop_link = connecting.rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
        let quest_link = dock_thread.join().unwrap().unwrap();
        assert_eq!(desktop_link.peer_fingerprint(), quest_fp);
        assert_eq!(quest_link.peer_fingerprint(), desktop_id.fingerprint());
        assert_eq!(desktop_link.path_kind(), PathKind::Direct);
        stop.store(true, Ordering::Release);
        drop(listener);
    }

    /// 跨网 P0 精确复现：直连 127.0.0.1:1 失败 + GitConnector 返回“无可用 Git”（对应 Personal 关闭账号发现），
    /// Desktop 与 Kvm 各 4 轮均必须通过在线中继成功建链且双向指纹匹配；指纹错配绝不降级；全路径失败给出明确诊断与建议。
    #[test]
    fn connect_smart_decouples_relay_from_failing_git_and_enforces_fp_security() {
        let relay = RelayServer::start(RelayConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 0)),
            ..RelayConfig::default()
        })
        .unwrap();
        let relay_addr = relay.local_addr().to_string();
        let agent_id = Arc::new(Identity::generate().unwrap());
        let ctl_id = Arc::new(Identity::generate().unwrap());
        let target_fp = agent_id.fingerprint();

        for service in [RelayService::Desktop, RelayService::Kvm] {
            let (tx, rx) = mpsc::channel();
            let standby = RelayStandby::start(
                relay_addr.clone(),
                service,
                None,
                agent_id.clone(),
                tx,
                None,
            )
            .unwrap();
            for round in 0..4 {
                for _ in 0..100 {
                    if standby.is_connected() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                assert!(standby.is_connected(), "{service:?} round {round} standby not connected");
                // 模拟 Some(Personal) 且关闭账号发现：GitConnector 立即报错且未消耗 relay_fallback。
                let git_conn: GitConnector = Box::new(|_fp, _id, _waker, _relay_fb| {
                    Err(LinkError::Relay("无可用 Git".to_owned()))
                });
                let connecting = connect_smart_with_policy(
                    vec!["127.0.0.1:1".to_owned()],
                    Some(RelayTarget {
                        addr: relay_addr.clone(),
                        service,
                        token: None,
                    }),
                    Some(git_conn),
                    ctl_id.clone(),
                    Some(target_fp),
                    None,
                    String::new(),
                    RoutePolicy::default(),
                )
                .unwrap();
                let ctl = connecting
                    .rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .expect("跨网中继不应因 Git 账号关闭被跳过");
                let agent = rx.recv_timeout(Duration::from_secs(5)).unwrap();
                assert_eq!(ctl.path_kind(), PathKind::Relay);
                assert_eq!(ctl.peer_fingerprint(), target_fp);
                assert_eq!(agent.peer_fingerprint(), ctl_id.fingerprint());
            }
        }

        // 指纹错误不得降级到中继或 Git。
        let wrong_id = Identity::generate().unwrap();
        let direct_listener = rf_link::Listener::bind("127.0.0.1:0".parse().unwrap(), &wrong_id).unwrap();
        let direct_addr = direct_listener.local_addr().unwrap().to_string();
        let accept_h = thread::spawn(move || {
            let _ = direct_listener.accept(None);
        });
        let git_called = Arc::new(AtomicBool::new(false));
        let git_called_c = git_called.clone();
        let c = connect_smart_with_policy(
            vec![direct_addr],
            Some(RelayTarget {
                addr: relay_addr.clone(),
                service: RelayService::Desktop,
                token: None,
            }),
            Some(Box::new(move |_, _, _, _| {
                git_called_c.store(true, Ordering::SeqCst);
                Err(LinkError::Closed)
            })),
            ctl_id.clone(),
            Some(target_fp),
            None,
            String::new(),
            RoutePolicy::default(),
        )
        .unwrap();
        let err = c.rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap_err();
        assert!(matches!(err, LinkError::FingerprintMismatch), "指纹不匹配必须立即终止: {err}");
        assert!(!git_called.load(Ordering::SeqCst), "指纹错配绝不能继续降级到 Git/中继");
        let _ = accept_h.join();

        // 所有路径失败时给出清晰原因与排查建议。
        let c_fail = connect_smart_with_policy(
            vec!["127.0.0.1:1".to_owned()],
            Some(RelayTarget {
                addr: "127.0.0.1:1".to_owned(),
                service: RelayService::Desktop,
                token: None,
            }),
            Some(Box::new(|_, _, _, _| Err(LinkError::Relay("无可用 Git".to_owned())))),
            ctl_id,
            Some(target_fp),
            None,
            String::new(),
            RoutePolicy::default(),
        )
        .unwrap();
        let diag = c_fail.rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap_err().to_string();
        assert!(
            diag.contains("直连") && diag.contains("Git") && diag.contains("中继") && diag.contains("建议"),
            "全路径失败诊断应包含直连/Git/中继原因与建议，实际：{diag}"
        );
    }
}
