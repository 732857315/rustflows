//! 控制端界面：把插件宿主交给统一 UI（`rf-ui`）。

pub use rf_ui::{Snapshot, SnapshotOptions, UiError};

use crate::{RunError, host, host_readonly};

/// 打开控制端窗口，直到关闭；若因自动更新优雅退出，在全部监听端口与插件完全停机后再拉起新版本。
pub(crate) fn launch() -> Result<(), RunError> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let mut guard = if std::env::var_os("RUSTFLOWS_DATA_DIR").is_none() {
        match crate::instance::acquire(&crate::data_dir(), rf_session::restore::is_update_restart())
        {
            crate::instance::Acquire::Primary(g) => Some(g),
            crate::instance::Acquire::AlreadyRunning => return Ok(()),
        }
    } else {
        None
    };

    rf_platform::set_app_icon_png(include_bytes!("../../../assets/icon.png"));
    if let Some(sampler) = rf_platform::make_main_thread_stall_sampler() {
        rf_ui::register_stall_sampler(sampler);
    }
    let host = host()?;
    let bus = host.bus();
    bus.set_start_silent(crate::is_start_silent());
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if let Some(g) = guard.as_mut() {
        g.attach_wake(bus.clone());
    }
    let res = rf_ui::run(Box::new(host)).map_err(|e| RunError::Ui(e.to_string()));
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    drop(guard);
    if let Some(exe) = bus.take_restart_exe()
        && let Err(e) = crate::updater::spawn_restarted_self(&exe)
    {
        return Err(RunError::Ui(e));
    }
    res
}

/// 不打开窗口，把界面渲染成 PNG（不改写账号中的本机服务端口）。
pub fn ui_snapshot(opts: &SnapshotOptions) -> Result<Snapshot, RunError> {
    let mut host = host_readonly()?;
    rf_ui::snapshot_png(&mut host, opts).map_err(|e| RunError::Ui(e.to_string()))
}
