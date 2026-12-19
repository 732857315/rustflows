//! RustFlows Rattle 强兼容插件（`rustflows.rattle`）。
//!
//! - 设置页中的“Rattle”标签页：展示本机 Rattle / LLVM 跨后端工具链状态，支持一键运行
//!   端到端 Rattle 强兼容自检，以及对任意 `.rt`/`.rs` 文件或 crate 目录做实时审计与试跑；
//! - 命令行子命令 `rustflows rattle <info|selftest|audit|transpile|build|run|verify|export-bazel|sidecar|sample>`：
//!   让 Rattle 语言代码无需改造即可在 macOS / Windows / Linux / ARM64 / RISC-V / ARM Cortex-M / WASM
//!   全后端编译运行，同时保留 AnTT 契约保护并双向衔接官方 Bazel 形式化验证。

mod cli;

use std::io::{self, Write};
use std::path::PathBuf;

use rf_plugin::{
    ActionId, Badge, CapabilitySet, CommandOutcome, CommandSpec, FieldId, Item, Manifest, Maturity,
    Plugin, Tone, View,
};
use rf_rattle::{
    AuditReport, RunReport, RunRequest, SelfTestReport, ToolchainStatus, audit_path, run_rattle,
    run_selftest,
};

const MANIFEST: Manifest = Manifest {
    id: "rustflows.rattle",
    name: "Rattle 强兼容",
    summary: "跨后端编译运行 Anthropic Rattle（.rt/.rs）、降级 AnTT 契约检查并双向导出 Bazel 证明工程。",
    maturity: Maturity::Ready,
    capabilities: CapabilitySet::EMPTY,
    platforms: rf_plugin::ALL_PLATFORMS,
};

/// 设置页操作：运行全链路 Rattle 强兼容自检。
pub const ACTION_SELFTEST: ActionId = ActionId("rattle-selftest");
/// 设置页操作：刷新本机工具链探测。
pub const ACTION_REFRESH: ActionId = ActionId("rattle-refresh");
/// 设置页操作：审计输入框中的 `.rt`/crate 路径。
pub const ACTION_AUDIT: ActionId = ActionId("rattle-audit");
/// 设置页操作：跨后端编译并试跑输入框中的 `.rt` 文件。
pub const ACTION_RUN: ActionId = ActionId("rattle-run");
/// 设置页输入框：待审计或试跑的 `.rt`/`.rs`/crate 路径。
pub const FIELD_TARGET_PATH: FieldId = FieldId("rattle-target-path");

#[derive(Debug, Default)]
struct RattlePlugin {
    toolchain: Option<ToolchainStatus>,
    target_path: String,
    last_selftest: Option<SelfTestReport>,
    last_audit: Option<Result<AuditReport, String>>,
    last_run: Option<Result<RunReport, String>>,
}

impl RattlePlugin {
    fn ensure_toolchain(&mut self) -> &ToolchainStatus {
        self.toolchain.get_or_insert_with(ToolchainStatus::detect)
    }
}

/// 创建 Rattle 强兼容插件实例。
pub fn plugin() -> Box<dyn Plugin> {
    Box::new(RattlePlugin::default())
}

impl Plugin for RattlePlugin {
    fn manifest(&self) -> &Manifest {
        &MANIFEST
    }

    fn settings(&mut self) -> Option<(String, View)> {
        let tc = self.ensure_toolchain().clone();
        let bare_list = if tc.bare_metal_targets.is_empty() {
            "未安装（可用 rustup target add 添加）".to_owned()
        } else {
            tc.bare_metal_targets.join(", ")
        };

        let mut view = View::new()
            .text(
                "在不改动 Anthropic Rattle（.rt/.rs）源码的前提下，将其强兼容编译到 macOS / Windows / Linux / ARM64 / 裸机（Cortex-M / RISC-V / WASM），把可判定 AnTT 契约自动降级为运行期/Kani 检查，并支持双向导出官方 Bazel 工程直送 Linux x86-64 证明。",
            )
            .card(
                Some("本机工具链与跨后端能力"),
                vec![
                    Item::Field {
                        label: "宿主平台".to_owned(),
                        value: format!("{}-{}", tc.host_arch, tc.host_os),
                    },
                    Item::Field {
                        label: "原生 Rattle 证明".to_owned(),
                        value: if tc.can_native_prove() {
                            "就绪（x86_64-linux 原生工具链可用）".to_owned()
                        } else if tc.native_rattle_host_supported {
                            "宿主支持，尚未安装 rattle/bazel".to_owned()
                        } else {
                            "自动跨后端兼容（可用 --remote 委托 Linux x64 节点证明）".to_owned()
                        },
                    },
                    Item::Field {
                        label: "跨后端编译引擎".to_owned(),
                        value: tc
                            .rustc_version
                            .clone()
                            .unwrap_or_else(|| "离线纯转译模式（无 rustc）".to_owned()),
                    },
                    Item::Field {
                        label: "Kani 形式化检查".to_owned(),
                        value: tc
                            .kani_version
                            .clone()
                            .unwrap_or_else(|| "未安装（支持导出 #[cfg(kani)] 义务）".to_owned()),
                    },
                    Item::Field {
                        label: "已安装裸机/WASM 目标".to_owned(),
                        value: bare_list,
                    },
                ],
            )
            .button(
                if self.last_selftest.is_some() {
                    "重新运行 Rattle 强兼容自检"
                } else {
                    "运行 Rattle 强兼容自检"
                },
                ACTION_SELFTEST,
                true,
            )
            .button("刷新工具链探测", ACTION_REFRESH, false)
            .section("源码审计与跨后端试跑")
            .field_button_secondary(
                FIELD_TARGET_PATH,
                ".rt / .rs 文件或 crate 目录",
                &self.target_path,
                "例如 crates/rf-bare 或 /path/to/main.rt",
                "审计兼容度",
                ACTION_AUDIT,
            )
            .button("跨后端编译并试跑该 .rt", ACTION_RUN, false);

        if let Some(report) = &self.last_selftest {
            let badge = if report.passed() {
                Badge::new("全部通过", Tone::Positive)
            } else {
                Badge::new("存在失败", Tone::Negative)
            };
            let items = report
                .items
                .iter()
                .map(|c| Item::Check {
                    badge: if c.passed {
                        Badge::new("通过", Tone::Positive)
                    } else {
                        Badge::new("失败", Tone::Negative)
                    },
                    title: c.name.clone(),
                    detail: c.detail.clone(),
                })
                .collect();
            view = view.summary(badge, report.summary()).card(None, items);
        }

        if let Some(audit_res) = &self.last_audit {
            match audit_res {
                Ok(rep) => {
                    let badge = if rep.native_rattle_provable {
                        Badge::new("原生证明就绪", Tone::Positive)
                    } else {
                        Badge::new("需拆离 FFI", Tone::Neutral)
                    };
                    let mut items = vec![
                        Item::Field {
                            label: "扫描文件".to_owned(),
                            value: format!(
                                "{} 个（.rt: {}，.rs: {}）",
                                rep.file_count, rep.rt_files, rep.rs_files
                            ),
                        },
                        Item::Field {
                            label: "提取契约".to_owned(),
                            value: format!(
                                "{} 条（自动降级 {} 条），ghost/Model {} 处",
                                rep.total_contracts, rep.lowered_contracts, rep.ghost_items
                            ),
                        },
                        Item::Field {
                            label: "unsafe / FFI".to_owned(),
                            value: format!("unsafe {} 处，extern FFI {} 处", rep.unsafe_count, rep.ffi_count),
                        },
                    ];
                    for rec in &rep.recommendations {
                        items.push(Item::Check {
                            badge: Badge::new("建议", Tone::Neutral),
                            title: "兼容说明".to_owned(),
                            detail: rec.clone(),
                        });
                    }
                    view = view
                        .summary(badge, format!("已审计 {}", rep.root.display()))
                        .card(Some("审计报告"), items);
                }
                Err(msg) => {
                    view = view.summary(Badge::new("审计失败", Tone::Negative), msg);
                }
            }
        }

        if let Some(run_res) = &self.last_run {
            match run_res {
                Ok(rep) => {
                    let badge = if rep.success {
                        Badge::new("运行成功", Tone::Positive)
                    } else if rep.contract_violated {
                        Badge::new("契约已拦截", Tone::Negative)
                    } else {
                        Badge::new("非零退出", Tone::Negative)
                    };
                    let detail = format!(
                        "退出码：{:?} | 编译 {}ms + 运行 {}ms | 契约 {}/{} 已降级",
                        rep.exit_code,
                        rep.build_ms,
                        rep.run_ms,
                        rep.lowered_contracts,
                        rep.total_contracts
                    );
                    let mut items = vec![Item::Field {
                        label: "执行摘要".to_owned(),
                        value: detail,
                    }];
                    if !rep.stdout.trim().is_empty() {
                        items.push(Item::Field {
                            label: "标准输出".to_owned(),
                            value: rep.stdout.trim().chars().take(400).collect(),
                        });
                    }
                    if !rep.stderr.trim().is_empty() {
                        items.push(Item::Field {
                            label: "标准错误".to_owned(),
                            value: rep.stderr.trim().chars().take(400).collect(),
                        });
                    }
                    view = view
                        .summary(badge, format!("后端：{}", rep.backend))
                        .card(Some("试跑输出"), items);
                }
                Err(msg) => {
                    view = view.summary(Badge::new("试跑失败", Tone::Negative), msg);
                }
            }
        }

        Some(("Rattle".to_owned(), view))
    }

    fn settings_field(&mut self, field: FieldId, value: String) {
        if field == FIELD_TARGET_PATH {
            self.target_path = value;
        }
    }

    fn settings_act(&mut self, action: ActionId) {
        if action == ACTION_SELFTEST {
            let report = run_selftest();
            self.toolchain = Some(report.toolchain.clone());
            self.last_selftest = Some(report);
        } else if action == ACTION_REFRESH {
            self.toolchain = Some(ToolchainStatus::detect());
        } else if action == ACTION_AUDIT {
            let trimmed = self.target_path.trim();
            if trimmed.is_empty() {
                self.last_audit = Some(Err("请先输入 .rt/.rs 文件或 crate 目录路径".to_owned()));
            } else {
                self.last_audit = Some(
                    audit_path(&PathBuf::from(trimmed)).map_err(|e| e.to_string()),
                );
            }
        } else if action == ACTION_RUN {
            let trimmed = self.target_path.trim();
            if trimmed.is_empty() {
                self.last_run = Some(Err("请先输入要试跑的 .rt 文件或项目目录路径".to_owned()));
            } else {
                self.last_run = Some(
                    run_rattle(&RunRequest::new(trimmed)).map_err(|e| e.to_string()),
                );
            }
        }
    }

    fn commands(&self) -> Vec<CommandSpec> {
        vec![CommandSpec {
            name: "rattle",
            summary: "Rattle 强兼容引擎（info/selftest/audit/transpile/build/run/verify/export-bazel/sidecar/sample）",
        }]
    }

    fn run_command(
        &mut self,
        _name: &str,
        args: &[String],
        out: &mut dyn Write,
    ) -> io::Result<CommandOutcome> {
        cli::run_rattle_cli(args, out)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn plugin_exposes_settings_and_cli_command() {
        let mut p = plugin();
        assert_eq!(p.manifest().id, "rustflows.rattle");
        assert!(p.pages().is_empty(), "Rattle 集成在设置页中，不额外占用侧边导航");
        let cmds = p.commands();
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].name, "rattle");

        let (title, view) = p.settings().unwrap();
        assert_eq!(title, "Rattle");
        assert!(view.actions().contains(&ACTION_SELFTEST));

        let mut buf = Vec::new();
        let outcome = p
            .run_command("rattle", &["info".to_owned(), "--json".to_owned()], &mut buf)
            .unwrap();
        assert_eq!(outcome, CommandOutcome::Success);
        let parsed: serde_json::Value = serde_json::from_slice(&buf).unwrap();
        assert!(parsed.get("host_os").is_some());
    }
}
