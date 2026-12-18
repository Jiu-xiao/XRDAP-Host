//! 1 对多无线配对槽位管理命令行（`xrdap radio ...`）：状态、扫描、切槽、别名、配对、清除。

use std::io::Write;
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use xrdap::dap::Probe;
use xrdap::lang::tr;
use xrdap::raw::control::{self, RadioPairState, RadioPeerSlot, RadioPeerSummary, RadioSettings};
use xrdap::trf;

use super::{CliResult, ProbeOpts};

#[derive(Subcommand, Debug)]
pub enum RadioCmd {
    #[command(
        about = tr(
            "Show radio settings and the 8 peer slots",
            "显示无线设置和 8 个对端配对槽位",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Status {
        #[command(flatten)]
        probe: ProbeOpts,
    },

    #[command(
        about = tr(
            "Scan all occupied peer slots on air (non-destructive PING) for online state and RSSI",
            "在控制信道上无破坏性扫描所有已配对槽位，探测在线状态与信号强度（RSSI）",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Scan {
        #[command(flatten)]
        probe: ProbeOpts,
    },

    #[command(
        about = tr(
            "Switch active radio peer slot by slot index (0..7) or alias",
            "按槽位号（0..7）或别名切换当前活动无线对端",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Select {
        #[command(flatten)]
        probe: ProbeOpts,
        #[arg(help_heading = super::arguments(), value_name = tr("SLOT|ALIAS", "槽位|别名"), help = tr(
            "Slot index 0..7 or exact slot alias",
            "槽位号 0..7 或槽位别名",
        ))]
        target: String,
    },

    #[command(
        about = tr(
            "Set or clear the alias (up to 16 UTF-8 bytes) of a slot",
            "设置或清空指定槽位的别名（最多 16 字节 UTF-8；省略别名则清空）",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Alias {
        #[command(flatten)]
        probe: ProbeOpts,
        #[arg(help_heading = super::arguments(), value_name = tr("SLOT", "槽位"), help = tr(
            "Slot index 0..7",
            "槽位号 0..7",
        ))]
        slot: u8,
        #[arg(help_heading = super::arguments(), value_name = tr("NAME", "别名"), help = tr(
            "Alias string (up to 16 bytes); omit to clear",
            "别名（最多 16 字节）；不写则清空",
        ))]
        name: Option<String>,
    },

    #[command(
        about = tr(
            "Start wireless pairing (optionally targeting slot 0..7 on RMLINK-S3)",
            "开始无线配对（RMLINK-S3 可指定写入槽位 0..7）",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Pair {
        #[command(flatten)]
        probe: ProbeOpts,
        #[arg(help_heading = super::arguments(), value_name = tr("SLOT", "槽位"), help = tr(
            "Optional target slot index 0..7 (defaults to current active slot)",
            "可选目标槽位号 0..7（默认写入当前活动槽位）",
        ))]
        slot: Option<u8>,
        #[arg(long, help = tr(
            "Return immediately after starting pairing without waiting for completion",
            "触发配对后立即返回，不等待配对完成",
        ))]
        no_wait: bool,
    },

    #[command(
        about = tr(
            "Clear one slot (0..7) or all slots (--all)",
            "清除指定槽位（0..7）或全部槽位（--all）",
        ),
        help_template = super::template(),
        disable_help_flag = true,
        next_help_heading = super::options()
    )]
    Clear(RadioClearArgs),
}

#[derive(Args, Debug)]
pub struct RadioClearArgs {
    #[command(flatten)]
    pub probe: ProbeOpts,
    #[arg(help_heading = super::arguments(), value_name = tr("SLOT", "槽位"),
        required_unless_present = "all", conflicts_with = "all", help = tr(
            "Slot index 0..7 to clear",
            "要清除的槽位号 0..7",
        ))]
    pub slot: Option<u8>,
    #[arg(long, help = tr("Clear all 8 slots", "清除全部 8 个槽位"))]
    pub all: bool,
}

impl RadioCmd {
    pub fn probe_opts(&self) -> &ProbeOpts {
        match self {
            RadioCmd::Status { probe }
            | RadioCmd::Scan { probe }
            | RadioCmd::Select { probe, .. }
            | RadioCmd::Alias { probe, .. }
            | RadioCmd::Pair { probe, .. }
            | RadioCmd::Clear(RadioClearArgs { probe, .. }) => probe,
        }
    }
}

fn radio_state_label(settings: &RadioSettings) -> &'static str {
    if settings.pair_state == RadioPairState::Running {
        return tr("pairing", "配对中");
    }
    if !settings.paired {
        return tr("unpaired", "未配对");
    }
    match settings.role_setting {
        control::RadioRoleSetting::Auto => match settings.role {
            control::RadioRole::Remote => tr("standby", "待命"),
            control::RadioRole::Host => tr("host active", "主机活跃"),
            control::RadioRole::Local => tr("wired", "有线会话"),
        },
        _ => settings.role.text(),
    }
}

fn format_peer_table(
    settings: &RadioSettings,
    summary: &RadioPeerSummary,
    slots: &[RadioPeerSlot],
) -> String {
    let mut s = format!(
        "{}\n",
        trf!(
            "Radio: setting={}, role={}, pair={}, active_slot={}, paired={}, state={}",
            "无线：配置角色={}，当前角色={}，配对={}，活动槽位={}，已配对={}，状态={}",
            settings.role_setting.text(),
            settings.role.text(),
            settings.pair_state.text(),
            summary.active_slot,
            if settings.paired {
                tr("yes", "是")
            } else {
                tr("no", "否")
            },
            radio_state_label(settings)
        )
    );
    for slot in slots {
        let marker = if slot.active { "*" } else { " " };
        let state = if !slot.valid {
            tr("empty", "空")
        } else if slot.online {
            tr("online", "在线")
        } else {
            tr("paired", "已配对")
        };
        let rssi = slot
            .rssi
            .map(|r| format!("{r} dBm"))
            .unwrap_or_else(|| "-".into());
        let alias = if slot.alias.is_empty() {
            "-".into()
        } else {
            slot.alias.clone()
        };
        let uid = if slot.valid {
            slot.short_uid()
        } else {
            "-".into()
        };
        let lid = if slot.valid {
            format!("0x{:08X}", slot.link_id)
        } else {
            "-".into()
        };
        s.push_str(&format!(
            "  {marker}[{}] {:<8} {:<16} {:<12} {:>8}  {}\n",
            slot.slot, state, alias, uid, rssi, lid
        ));
    }
    s
}

fn resolve_slot_target(target: &str, slots: &[RadioPeerSlot]) -> Option<u8> {
    let trimmed = target.trim();
    if let Ok(idx) = trimmed.parse::<u8>() {
        if idx < control::RADIO_MAX_SLOTS {
            return Some(idx);
        }
    }
    slots
        .iter()
        .find(|s| !s.alias.is_empty() && s.alias == trimmed)
        .map(|s| s.slot)
}

pub fn cmd_radio(probe: &mut Probe, op: &RadioCmd, out: &mut dyn Write) -> CliResult {
    match op {
        RadioCmd::Status { .. } => {
            let settings = probe.radio_settings()?;
            match probe.radio_peers() {
                Ok((st, summary, slots)) => {
                    write!(out, "{}", format_peer_table(&st, &summary, &slots))?;
                }
                Err(xrdap::Error::Status {
                    status: control::STATUS_UNSUPPORTED,
                    ..
                }) => {
                    writeln!(
                        out,
                        "{}",
                        trf!(
                            "Radio (1:1 probe): setting={}, role={}, paired={}, link_id=0x{:08X}",
                            "无线（1对1 探针）：配置角色={}，当前角色={}，已配对={}，link_id=0x{:08X}",
                            settings.role_setting.text(),
                            settings.role.text(),
                            if settings.paired {
                                tr("yes", "是")
                            } else {
                                tr("no", "否")
                            },
                            settings.link_id
                        )
                    )?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        RadioCmd::Scan { .. } => {
            let summary = match probe.radio_scan_peers(None) {
                Ok(s) => s,
                Err(xrdap::Error::Status {
                    status: control::RADIO_STATUS_BUSY,
                    ..
                }) => {
                    return Err(tr(
                        "Probe is busy (active debug/UART session, pairing, or forced HOST mode); disconnect or switch role to AUTO before scanning",
                        "探针忙（当前有活动调试/串口会话、正在配对或处于强制 HOST 模式），请断开或将角色切回 AUTO 后再扫描",
                    )
                    .into());
                }
                Err(e) => return Err(e.into()),
            };
            let (st, _, slots) = probe.radio_peers()?;
            write!(out, "{}", format_peer_table(&st, &summary, &slots))?;
        }
        RadioCmd::Select { target, .. } => {
            let (_, _, slots) = probe.radio_peers()?;
            let Some(slot_idx) = resolve_slot_target(target, &slots) else {
                return Err(trf!(
                    "Slot or alias {target:?} not found (expected 0..7 or an existing alias)",
                    "找不到槽位或别名 {target:?}（应为 0..7 或已设置的别名）"
                )
                .into());
            };
            let (active, valid) = probe.radio_select_slot(slot_idx)?;
            writeln!(
                out,
                "{}",
                trf!(
                    "Active slot switched to [{active}] ({})",
                    "已切换到槽位 [{active}]（{}）",
                    if valid {
                        slots
                            .get(usize::from(active))
                            .map(|s| s.display_name())
                            .unwrap_or_default()
                    } else {
                        tr("empty slot", "空槽").into()
                    }
                )
            )?;
        }
        RadioCmd::Alias { slot, name, .. } => {
            let alias = name.as_deref().unwrap_or("");
            probe.radio_set_alias(*slot, alias)?;
            if alias.is_empty() {
                writeln!(
                    out,
                    "{}",
                    trf!("Cleared alias of slot [{slot}]", "已清空槽位 [{slot}] 别名")
                )?;
            } else {
                writeln!(
                    out,
                    "{}",
                    trf!(
                        "Slot [{slot}] alias set to {alias:?}",
                        "槽位 [{slot}] 别名已设为 {alias:?}"
                    )
                )?;
            }
        }
        RadioCmd::Pair { slot, no_wait, .. } => {
            probe.radio_pair(*slot)?;
            writeln!(
                out,
                "{}",
                match slot {
                    Some(s) => trf!(
                        "Pairing started on slot [{s}]...",
                        "已开始在槽位 [{s}] 配对……"
                    ),
                    None => tr("Pairing started...", "已开始配对……").into(),
                }
            )?;
            if *no_wait {
                return Ok(());
            }
            let start = Instant::now();
            let deadline = start + Duration::from_secs(12);
            let mut saw_running = false;
            loop {
                thread::sleep(Duration::from_millis(150));
                let st = probe.radio_settings()?;
                match st.pair_state {
                    RadioPairState::Running => {
                        saw_running = true;
                        if Instant::now() >= deadline {
                            writeln!(
                                out,
                                "{}",
                                tr(
                                    "Timed out waiting for pairing to finish",
                                    "等待配对结束超时"
                                )
                            )?;
                            break;
                        }
                    }
                    RadioPairState::Done => {
                        writeln!(
                            out,
                            "{}",
                            trf!(
                                "Pairing succeeded (link_id=0x{:08X})",
                                "配对成功（link_id=0x{:08X}）",
                                st.link_id
                            )
                        )?;
                        break;
                    }
                    RadioPairState::Idle
                        if !saw_running && start.elapsed() < Duration::from_secs(1) => {}
                    RadioPairState::Failed | RadioPairState::Idle => {
                        return Err(tr(
                            "Pairing finished without finding a peer",
                            "配对结束，未找到对端探针",
                        )
                        .into());
                    }
                }
            }
        }
        RadioCmd::Clear(args) => {
            let target = if args.all { None } else { args.slot };
            probe.radio_clear_slot(target)?;
            match target {
                Some(s) => writeln!(out, "{}", trf!("Cleared slot [{s}]", "已清除槽位 [{s}]"))?,
                None => writeln!(out, "{}", tr("Cleared all 8 slots", "已清除全部 8 个槽位"))?,
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xrdap::raw::control::RadioRole;

    #[test]
    fn resolves_slot_by_index_or_alias() {
        let mut s0 = RadioPeerSlot {
            slot: 0,
            valid: true,
            active: true,
            online: false,
            rssi: None,
            link_id: 1,
            peer_uid: [0; 12],
            alias: "stm32g4".into(),
        };
        let s1 = RadioPeerSlot {
            slot: 1,
            valid: true,
            active: false,
            online: true,
            rssi: Some(-44),
            link_id: 2,
            peer_uid: [0xE0; 12],
            alias: "".into(),
        };
        let slots = vec![s0.clone(), s1];
        assert_eq!(resolve_slot_target("1", &slots), Some(1));
        assert_eq!(resolve_slot_target("stm32g4", &slots), Some(0));
        assert_eq!(resolve_slot_target("missing", &slots), None);
        assert_eq!(resolve_slot_target("8", &slots), None);

        s0.rssi = Some(-51);
        let text = format_peer_table(
            &RadioSettings {
                role_setting: control::RadioRoleSetting::Auto,
                rate: 0,
                paired: true,
                safe_mode: false,
                role: RadioRole::Host,
                pair_state: RadioPairState::Idle,
                link_id: 1,
                peer_uid: [0; 12],
            },
            &RadioPeerSummary {
                slot_count: 8,
                active_slot: 0,
                valid_mask: 3,
                online_mask: 2,
                rssi: [Some(-51), Some(-44), None, None, None, None, None, None],
            },
            &slots,
        );
        assert!(text.contains("*[0]"));
        assert!(text.contains("stm32g4"));
        assert!(text.contains("-44 dBm"));
        assert!(text.contains("state=") || text.contains("状态="));
    }
}
