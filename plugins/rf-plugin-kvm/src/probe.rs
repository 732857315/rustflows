//! 在线探测：定期尝试连接本人其他设备的键鼠共享端口，用于设备卡片上的在线状态。
//!
//! 只建立 TCP 连接后立即关闭，不发送任何数据；对方的监听器把它当作一次失败的握手忽略。

use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use rf_plugin::Waker;

const INTERVAL: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_millis(600);

#[derive(Default)]
struct State {
    targets: Vec<(String, Vec<SocketAddr>)>,
    online: HashMap<String, bool>,
    waker: Option<Waker>,
}

/// 后台在线探测。
pub(crate) struct Prober {
    state: Arc<Mutex<State>>,
    stop: Arc<AtomicBool>,
    started: bool,
}

impl Default for Prober {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(State::default())),
            stop: Arc::new(AtomicBool::new(false)),
            started: false,
        }
    }
}

impl Prober {
    pub(crate) fn set_waker(&self, waker: Waker) {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .waker = Some(waker);
    }

    /// 更新要探测的设备（指纹与地址）。第一次设置时启动后台线程。
    pub(crate) fn set_targets(&mut self, targets: Vec<(String, Vec<SocketAddr>)>) {
        {
            let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            s.online
                .retain(|fp, _| targets.iter().any(|(t, _)| t == fp));
            s.targets = targets;
        }
        if !self.started {
            self.started = true;
            let (state, stop) = (self.state.clone(), self.stop.clone());
            let _ = thread::Builder::new()
                .name("rf-kvm-probe".to_owned())
                .spawn(move || run(&state, &stop));
        }
    }

    /// 某台设备是否在线；还没探测过时为 None。
    pub(crate) fn online(&self, fingerprint: &str) -> Option<bool> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .online
            .get(fingerprint)
            .copied()
    }
}

impl Drop for Prober {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run(state: &Arc<Mutex<State>>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        let targets = state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .targets
            .clone();
        for (fp, addrs) in targets {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            let up = addrs
                .iter()
                .any(|a| TcpStream::connect_timeout(a, TIMEOUT).is_ok());
            let mut s = state.lock().unwrap_or_else(PoisonError::into_inner);
            if s.online.insert(fp, up) != Some(up)
                && let Some(w) = &s.waker
            {
                w();
            }
        }
        let mut waited = Duration::ZERO;
        while waited < INTERVAL && !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(100));
            waited += Duration::from_millis(100);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::time::Instant;

    use super::*;

    #[test]
    fn reports_reachable_and_unreachable_devices() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let up = listener.local_addr().unwrap();
        let down = {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap()
        };
        let mut p = Prober::default();
        p.set_targets(vec![("a".into(), vec![up]), ("b".into(), vec![down])]);
        let deadline = Instant::now() + Duration::from_secs(5);
        while (p.online("a").is_none() || p.online("b").is_none()) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(p.online("a"), Some(true));
        assert_eq!(p.online("b"), Some(false));
        assert_eq!(p.online("c"), None);
    }
}
