//! 诊断与自检插件。
//!
//! - 页面“自检”：运行协议核心自检并展示每一项结果；
//! - 子命令 `selftest`：在命令行运行同一组检查，失败时以非零状态退出。
//!
//! 自检在本进程内让控制端和被控端会话经过真实的分帧与 Protobuf 编解码互相通信，
//! 不使用网络，也不调用平台 API，因此在所有平台上都能运行。

mod selftest;

use std::io::{self, Write};

use rf_plugin::{
    ActionId, Badge, CapabilitySet, CommandOutcome, CommandSpec, Item, Manifest, Maturity, PageId,
    PageSpec, Plugin, Tone, View,
};

pub use selftest::{Check, SelfTestReport, run_selftest};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.diagnostics",
    name: "诊断与自检",
    summary: "在本机验证协议核心：握手、授权、输入防卡键、看门狗与分帧上限。",
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY,
    platforms: rf_plugin::ALL_PLATFORMS,
};

/// 自检页面。
pub const PAGE: PageId = PageId("selftest");
/// 运行自检。
pub const RUN: ActionId = ActionId("run");

#[derive(Debug, Default)]
struct Diagnostics {
    last: Option<SelfTestReport>,
}

/// 创建插件实例。
pub fn plugin() -> Box<dyn Plugin> {
    Box::new(Diagnostics::default())
}

impl Plugin for Diagnostics {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn pages(&self) -> Vec<PageSpec> {
        vec![PageSpec {
            id: PAGE,
            title: "自检".to_owned(),
            order: 100,
        }]
    }

    fn view(&mut self, _page: PageId) -> View {
        let label = if self.last.is_some() {
            "重新运行"
        } else {
            "运行自检"
        };
        let view = View::new()
            .text("在本机进程内运行控制端与被控端会话，经过真实的分帧与 Protobuf 编解码，验证协议核心在这台设备上的行为。不使用网络，也不调用平台 API。")
            .button(label, RUN, true);
        let Some(report) = &self.last else {
            return view;
        };
        let badge = if report.passed() {
            Badge::new("全部通过", Tone::Positive)
        } else {
            Badge::new("有失败项", Tone::Negative)
        };
        let items = report
            .checks
            .iter()
            .map(|c| Item::Check {
                badge: if c.passed {
                    Badge::new("通过", Tone::Positive)
                } else {
                    Badge::new("失败", Tone::Negative)
                },
                title: c.name.to_owned(),
                detail: c.detail.clone(),
            })
            .collect();
        view.summary(badge, report.summary()).card(None, items)
    }

    fn act(&mut self, _page: PageId, action: ActionId) {
        if action == RUN {
            self.last = Some(run_selftest());
        }
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![CommandSpec {
            name: "selftest",
            summary: "在本机运行协议核心自检",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        _args: &[String],
        out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        let report = run_selftest();
        write!(out, "{report}")?;
        Ok(if report.passed() {
            CommandOutcome::Success
        } else {
            CommandOutcome::Failure
        })
    }
}

#[cfg(test)]
mod tests {
    use rf_plugin::Block;

    use super::*;

    #[test]
    fn page_shows_results_after_running() {
        let mut p = plugin();
        let before = p.view(PAGE);
        assert_eq!(before.actions(), vec![RUN]);
        assert!(
            !before
                .blocks
                .iter()
                .any(|b| matches!(b, Block::Card { .. }))
        );
        p.act(PAGE, RUN);
        let after = p.view(PAGE);
        let card = after.blocks.iter().find_map(|b| match b {
            Block::Card { items, .. } => Some(items.len()),
            _ => None,
        });
        assert_eq!(card, Some(7));
    }

    #[test]
    fn command_reports_success() {
        let mut p = plugin();
        let mut out = Vec::new();
        let r = p.run_command("selftest", &[], &mut out).unwrap();
        assert_eq!(r, CommandOutcome::Success);
        assert!(String::from_utf8(out).unwrap().contains("7/7"));
    }
}
