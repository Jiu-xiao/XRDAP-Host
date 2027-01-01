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
    #[command(about=tr("Inspect or persist a USB route (host requires alias or slot and MAC)", "查看或保存 USB 路由，host 指定别名或槽位和 MAC"))]
    Route {
        #[command(flatten)]
        probe: ProbeOpts,
        #[arg(value_parser=["local","host","remote","auto"])]
        mode: Option<String>,
        #[arg(long, value_parser=clap::value_parser!(u8).range(0..8))]
        slot: Option<u8>,
        #[arg(long)]
        mac: Option<String>,
        /// Exact, unique paired alias on this USB probe.
        #[arg(long, conflicts_with = "slot")]
        alias: Option<String>,
        /// Expected eight-digit hexadecimal pairing link ID.
        #[arg(long)]
        link: Option<String>,
    },
    #[command(about=tr("Read or save button cycle policy","查看或保存短按切换模式"))]
    Cycle {
        #[command(flatten)]
        probe: ProbeOpts,
        #[arg(value_parser=["paired","all","limit"])]
        mode: Option<String>,
        #[arg(value_parser=clap::value_parser!(u8).range(1..=8),required_if_eq("mode","limit"))]
        limit: Option<u8>,
    },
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
            RadioCmd::Route { probe, .. }
            | RadioCmd::Cycle { probe, .. }
            | RadioCmd::Status { probe }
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
            // Keep the numeric-slot syntax compatible with existing persisted aliases.
            return Some(idx);
        }
    }
    unique_alias(trimmed, slots).map(|s| s.slot)
}

fn unique_alias<'a>(name: &str, slots: &'a [RadioPeerSlot]) -> Option<&'a RadioPeerSlot> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_control) {
        return None;
    }
    let mut matches = slots.iter().filter(|s| s.alias == name);
    let first = matches.next()?;
    (first.valid && matches.next().is_none()).then_some(first)
}

pub fn cmd_radio(probe: &mut Probe, op: &RadioCmd, out: &mut dyn Write) -> CliResult {
    match op {
        RadioCmd::Route {
            mode,
            slot,
            mac,
            alias,
            link,
            probe: opts,
        } => {
            use control::RadioRoleSetting as Role;
            let (mut settings, mut summary, mut peers) = probe.radio_peers()?;
            if mode.as_deref() != Some("host") && (alias.is_some() || link.is_some()) {
                return Err(tr(
                    "Alias and link require host mode",
                    "别名和链路 ID 只能用于主机模式",
                )
                .into());
            }
            let selected = if let Some(name) = alias {
                let requested_serial = opts.probe.as_deref().and_then(|s| s.strip_prefix("usb:"));
                let serial_matches = requested_serial.is_some_and(|serial| {
                    serial.strip_prefix("XRobot-XRDAP-").is_some_and(|mac| {
                        mac.len() == 12 && mac.bytes().all(|c| c.is_ascii_hexdigit())
                    }) && probe.usb_serial() == Some(serial)
                });
                if !serial_matches {
                    return Err(tr(
                        "Alias requires -p usb:XRobot-XRDAP-<full MAC> matching the open probe",
                        "按别名选择须使用 -p usb:XRobot-XRDAP-<完整 MAC>，且与已打开的探针一致",
                    )
                    .into());
                }
                let peer =
                    unique_alias(name, &peers).ok_or("Missing, empty or ambiguous paired alias")?;
                if mac
                    .as_ref()
                    .is_some_and(|m| !peer.short_uid().eq_ignore_ascii_case(m))
                {
                    return Err("Alias MAC mismatch".into());
                }
                Some((peer.slot, peer.short_uid()))
            } else {
                None
            };
            let slot = selected.as_ref().map(|s| s.0).or(*slot);
            let mac = selected.as_ref().map(|s| &s.1).or(mac.as_ref());
            let expected = peers
                .iter()
                .find(|p| Some(p.slot) == slot && p.valid)
                .cloned();
            if link.as_ref().is_some_and(|id| {
                id.len() != 8
                    || !id.bytes().all(|c| c.is_ascii_hexdigit())
                    || !expected
                        .as_ref()
                        .is_some_and(|p| format!("{:08X}", p.link_id).eq_ignore_ascii_case(id))
            }) {
                return Err(tr("Pairing link mismatch", "配对链路 ID 不匹配").into());
            }
            let requested = match (mode.as_deref(), &slot, mac) {
                (Some("remote"), None, None) => Some(Role::Remote),
                (None, None, None) => None,
                (Some("auto"), None, None) => Some(Role::Auto),
                (Some("local"), None, None) => Some(Role::Local),
                (Some("host"), Some(i), Some(uid))
                    if !settings.safe_mode
                        && expected.as_ref().is_some_and(|p| {
                            p.slot == *i && p.short_uid().eq_ignore_ascii_case(uid)
                        }) =>
                {
                    Some(Role::Host)
                }
                _ => return Err("Invalid route, unsafe mode or peer mismatch".into()),
            };
            if let Some(role) = requested {
                if settings.pair_state == RadioPairState::Running {
                    return Err("Pairing in progress".into());
                }
                if let Some(peer) = &expected {
                    if summary.active_slot != peer.slot {
                        probe.radio_select_checked(peer)?;
                    }
                }
                probe.radio_set_role_checked(role, expected.as_ref())?;
                (settings, summary, peers) = probe.radio_peers()?;
                if settings.role_setting != role || slot.is_some_and(|i| summary.active_slot != i) {
                    return Err("Route readback failed".into());
                }
            }
            let active = peers
                .iter()
                .find(|p| p.slot == summary.active_slot)
                .ok_or("Missing active slot")?;
            if requested.is_some()
                && (settings.pair_state == RadioPairState::Running
                    || expected
                        .as_ref()
                        .is_some_and(|peer| !active.same_binding(peer))
                    || alias
                        .as_ref()
                        .is_some_and(|name| unique_alias(name, &peers).map(|p| p.slot) != slot))
            {
                return Err("Route identity changed during selection".into());
            }
            if settings.role_setting == Role::Local && settings.role != control::RadioRole::Local {
                return Err("LOCAL role override detected".into());
            }
            if settings.role_setting == Role::Host
                && (settings.role != control::RadioRole::Host
                    || settings.safe_mode
                    || !settings.paired
                    || !active.valid
                    || active.peer_uid != settings.peer_uid
                    || active.link_id != settings.link_id
                    || mac
                        .as_ref()
                        .is_some_and(|m| !active.short_uid().eq_ignore_ascii_case(m)))
            {
                return Err("HOST peer mismatch or unavailable".into());
            }
            writeln!(
                out,
                "route {} {} {}",
                settings.role_setting.text(),
                summary.active_slot,
                settings.pair_state as u8
            )?;
            for peer in peers.iter().filter(|p| p.valid) {
                writeln!(
                    out,
                    "peer {} {} {:08X}",
                    peer.slot,
                    peer.short_uid(),
                    peer.link_id
                )?;
            }
        }
        RadioCmd::Cycle { mode, limit, .. } => {
            let unsupported = tr("Unsupported firmware", "当前固件不支持切换模式");
            let current = probe.radio_cycle(None)?.ok_or(unsupported)?;
            let (m, n) = match (mode.as_deref(), limit) {
                (None, None) => current,
                (Some("paired"), None) => probe
                    .radio_cycle(Some((0, current.1)))?
                    .ok_or(unsupported)?,
                (Some("all"), None) => probe
                    .radio_cycle(Some((1, current.1)))?
                    .ok_or(unsupported)?,
                (Some("limit"), Some(n)) => probe.radio_cycle(Some((2, *n)))?.ok_or(unsupported)?,
                _ => return Err("cycle [paired | all | limit 1..8]".into()),
            };
            match m {
                0 => writeln!(out, "paired")?,
                1 => writeln!(out, "all")?,
                _ => writeln!(out, "limit {n}")?,
            }
        }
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
            let expected = slots
                .iter()
                .find(|p| p.slot == slot_idx)
                .ok_or("Missing peer slot")?;
            let (active, valid) = probe.radio_select_checked(expected)?;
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
    fn alias_route_pins_the_open_usb_probe() {
        use clap::Parser;
        use xrdap::raw::transport::Transport;
        use xrdap_sim::{Link, Sim, SERIAL};

        struct UsbLink(Link);

        impl Transport for UsbLink {
            fn describe(&self) -> String {
                "simulated USB control interface".into()
            }

            fn usb_serial(&self) -> Option<&str> {
                Some(SERIAL)
            }

            fn send(&mut self, _: &[u8]) -> xrdap::Result<()> {
                panic!("local route must not send DAP INFO to the remote target")
            }

            fn recv(&mut self, _: Duration) -> xrdap::Result<Vec<u8>> {
                unreachable!()
            }

            fn control(&mut self, request: &[u8]) -> xrdap::Result<Option<Vec<u8>>> {
                self.0.control(request)
            }
        }

        let sim = Sim::new();
        sim.enable_radio_slots(0, 3, [false; 8]);
        let mut p = Probe::new(Box::new(UsbLink(sim.link())), Duration::from_secs(1));
        p.radio_set_alias(1, "bench-a").unwrap();
        let route = |probe: &mut Probe, usb: &str| {
            let cli = super::super::Cli::try_parse_from([
                "xrdap", "radio", "route", "-p", usb, "host", "--alias", "bench-a",
            ])
            .unwrap();
            let Some(super::super::Cmd::Radio { op }) = cli.cmd else {
                panic!("Not a radio command");
            };
            let mut out = Vec::new();
            cmd_radio(probe, &op, &mut out).map(|()| String::from_utf8(out).unwrap())
        };
        assert!(route(&mut p, "usb:XRobot-XRDAP-000000000000").is_err());
        assert_eq!(p.radio_peers_summary().unwrap().active_slot, 0);
        assert!(!sim.control_requests().iter().any(|r| {
            matches!(
                r.first(),
                Some(&control::OP_RADIO_SELECT_SLOT | &control::OP_RADIO_SET_ROLE)
            )
        }));
        let output = route(&mut p, &format!("usb:{SERIAL}")).unwrap();
        assert!(output.starts_with("route HOST 1 0\n"));
        let (_, _, slots) = p.radio_peers().unwrap();
        // A different process can change a binding after the GUI displays it.
        // An alias change deliberately invalidates the displayed snapshot.
        p.radio_set_alias(1, "renamed").unwrap();
        assert!(p
            .radio_set_role_checked(control::RadioRoleSetting::Host, Some(&slots[1]))
            .is_err());
    }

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

        let mut duplicate = slots.clone();
        duplicate[1].alias = "0".into();
        // Legacy numeric aliases must never shadow explicit numeric slots.
        assert_eq!(resolve_slot_target("0", &duplicate), Some(0));
        duplicate[0].alias = "0".into();
        assert_eq!(resolve_slot_target("0", &duplicate), Some(0));
        duplicate[0].alias = "stm32g4".into();
        duplicate[1].alias = "stm32g4".into();
        assert!(unique_alias("stm32g4", &duplicate).is_none());
        duplicate[0].valid = false;
        assert!(unique_alias("stm32g4", &duplicate).is_none());
        assert!(unique_alias("stm32g4", &duplicate[..1]).is_none());
        assert!(unique_alias("", &slots).is_none());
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
