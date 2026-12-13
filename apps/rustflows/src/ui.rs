//! 控制端界面：把插件宿主交给统一 UI（`rf-ui`）。

pub use rf_ui::{Snapshot, SnapshotOptions, UiError};

use crate::{RunError, host, host_readonly};

/// 打开控制端窗口，直到关闭。
pub(crate) fn launch() -> Result<(), RunError> {
    rf_platform::set_app_icon_png(include_bytes!("../../../assets/icon.png"));
    let host = host()?;
    rf_ui::run(Box::new(host)).map_err(|e| RunError::Ui(e.to_string()))
}

/// 不打开窗口，把界面渲染成 PNG（不改写账号中的本机服务端口）。
pub fn ui_snapshot(opts: &SnapshotOptions) -> Result<Snapshot, RunError> {
    let mut host = host_readonly()?;
    rf_ui::snapshot_png(&mut host, opts).map_err(|e| RunError::Ui(e.to_string()))
}
