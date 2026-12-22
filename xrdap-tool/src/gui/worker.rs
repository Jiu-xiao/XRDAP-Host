//! 后台线程：独占探针，执行界面发来的命令，把结果和采样帧送回界面。
//! 界面线程不直接碰探针，USB/串口/TCP 的阻塞读写都在这里。

use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::time::Duration;

use xrdap::addr::Spec;
use xrdap::cortex::{self, AfterReset, CoreStatus};
use xrdap::dap::Probe;
use xrdap::expr::Target;
use xrdap::lang::tr;
use xrdap::open::{self, OpenOptions};
use xrdap::raw::control::{self, RadioRoleSetting};
use xrdap::share::{Event as ShareEvent, Protocol, Share};
use xrdap::trf;
use xrdap::watch::{HostFrame, Sampler, Stats, Var};
use xrdap::{
    item_status_text, Item, ItemResult, RadioPairState, RadioPeerSlot, RadioPeerSummary,
    RadioSettings, WifiStatus,
};

/// 共享为 USB DAP 时的监听地址：只给本机用
pub const SHARE_LISTEN: &str = "127.0.0.1:3240";

/// 连哪块探针：探针说明（和命令行的 -p 一样，空为自动选择），`baud` 只对串口有用。
#[derive(Debug, Clone)]
pub struct Conn {
    pub spec: String,
    pub baud: Option<u32>,
}

pub enum Cmd {
    Connect(Conn, u32),
    ReconnectTarget(u32),
    Disconnect,
    /// 读一次，tag 原样带回
    Read(u64, Vec<Target>),
    Write(Target, Vec<u8>),
    Start {
        targets: Vec<Target>,
        divs: Vec<u16>,
        period_us: u32,
        stop_on_full: bool,
    },
    Stop,
    /// 读内核状态；界面每隔一段时间发一次
    PollCore,
    Core(CoreCmd),
    /// 开始或停止共享为 USB DAP（USB/IP）。共享期间别的命令都不执行
    Share(bool),
    /// 查询探针的 Wi-Fi 状态
    WifiStatus,
    /// 保存或清除热点参数；成功后探针约 0.5 秒重启，连接随之断开
    WifiApply(WifiChange),
    RadioRefresh,
    RadioScan,
    RadioCycle(u8, u8),
    RadioSelect(RadioPeerSlot),
    RadioRoute(RadioRoleSetting, RadioPeerSlot),
    RadioSetAlias(RadioPeerSlot, String),
    RadioClear(Option<u8>),
    RadioPair(Option<u8>),
}

#[derive(Debug, Clone)]
pub struct RadioPanelData {
    pub settings: RadioSettings,
    pub summary: RadioPeerSummary,
    pub cycle: Result<Option<(u8, u8)>, String>,
    pub slots: Vec<RadioPeerSlot>,
}

#[derive(Debug, Clone)]
pub enum WifiChange {
    Set { ssid: String, password: String },
    Clear,
}

#[derive(Debug, Clone, Copy)]
pub enum CoreCmd {
    Halt,
    Resume,
    Reset(AfterReset),
}

/// 失败的是哪一类操作：界面只结束这一类“进行中”的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Connect,
    Read,
    Sample,
    Share,
    Wifi,
    Radio,
}

pub enum Event {
    Connected {
        probe: String,
        target: Result<String, String>,
    },
    Target(Result<String, String>),
    Disconnected,
    /// 一个操作失败；`msg` 直接给用户看
    Failed {
        op: Op,
        msg: String,
    },
    ReadDone(u64, Vec<ItemResult>),
    WriteDone {
        name: String,
        ok: bool,
        text: String,
    },
    /// 开始采样；`phases` 是每个变量的 (分频, 相位)
    Started {
        phases: Vec<(u16, u16)>,
    },
    Frames(Vec<HostFrame>),
    Stats(Stats),
    Stopped,
    /// 内核型号（连接后读一次）
    CoreInfo(String),
    /// 内核状态；cmd 为 Some 时是停住、继续、复位的结果
    Core {
        cmd: Option<CoreCmd>,
        status: Result<CoreStatus, String>,
    },
    /// 开始共享：挂载命令和虚拟 USB 设备的名字
    Sharing {
        attach: String,
        device: String,
    },
    /// 共享中客户端连上或断开
    Share(ShareEvent),
    /// 共享结束，探针交回界面
    ShareStopped,
    /// Wi-Fi 查询的结果；Err 是探针不支持或读取失败的原因
    WifiStatus(Result<WifiStatus, String>),
    /// 保存或清除热点参数成功，探针正在重启（随后还有一个 Disconnected）
    WifiApplied {
        cleared: bool,
    },
    RadioPeers(Result<RadioPanelData, String>),
    RadioPaired {
        slot: Option<u8>,
        link_id: u32,
    },
}

fn failed(op: Op, msg: impl Into<String>) -> Event {
    Event::Failed {
        op,
        msg: msg.into(),
    }
}

fn not_connected() -> &'static str {
    tr("Not connected yet", "还没有连接")
}

fn no_target() -> &'static str {
    tr("No target connected", "未连接目标")
}

const TIMEOUT: Duration = Duration::from_millis(2000);

fn open(conn: &Conn) -> Result<Probe, String> {
    let opts = OpenOptions {
        timeout: TIMEOUT,
        baud: conn.baud,
        ..OpenOptions::default()
    };
    open::open(&Spec::parse(&conn.spec), &opts).map_err(|e| e.to_string())
}

fn items_of(targets: &[Target]) -> Vec<Item> {
    targets
        .iter()
        .enumerate()
        .map(|(i, t)| t.item(i as u16))
        .collect()
}

/// 写一个变量并读回一次。
fn write_target(probe: &mut Probe, target: &Target, bytes: &[u8]) -> Event {
    let (ok, text) = match target.write(probe, bytes) {
        Ok(()) => match target.read(probe) {
            Ok(v) => (true, trf!("read back {}", "读回 {}", target.ty.format(&v))),
            Err(e) => (true, trf!("read back failed: {e}", "读回失败：{e}")),
        },
        Err(xrdap::Error::Item { status, .. }) => (false, item_status_text(status, &target.chain)),
        Err(e) => (false, e.to_string()),
    };
    Event::WriteDone {
        name: target.name.clone(),
        ok,
        text,
    }
}

fn read_targets(probe: &mut Probe, tag: u64, targets: &[Target]) -> Event {
    match probe.read(&items_of(targets)) {
        Ok(r) => Event::ReadDone(tag, r),
        Err(e) => failed(Op::Read, trf!("Read failed: {e}", "读取失败：{e}")),
    }
}

fn core_cmd(probe: &mut Probe, cmd: CoreCmd) -> Event {
    let status = match cmd {
        CoreCmd::Halt => cortex::halt(probe),
        CoreCmd::Resume => cortex::resume(probe),
        CoreCmd::Reset(after) => cortex::reset(probe, after),
    };
    Event::Core {
        cmd: Some(cmd),
        status: status.map_err(|e| e.to_string()),
    }
}

fn wifi_status(probe: &mut Probe) -> Event {
    Event::WifiStatus(probe.wifi_status().map_err(|e| e.to_string()))
}

fn set_radio_route(
    probe: &mut Probe,
    role: RadioRoleSetting,
    expected: &RadioPeerSlot,
) -> Result<(), String> {
    let verify = |probe: &mut Probe, readback: bool| -> Result<(), String> {
        let (settings, summary, slots) = probe.radio_peers().map_err(|e| e.to_string())?;
        if settings.pair_state == RadioPairState::Running
            || (readback && settings.role_setting != role)
            || summary.active_slot != expected.slot
            || !slots.iter().any(|p| {
                p.slot == expected.slot
                    && p.valid == expected.valid
                    && p.peer_uid == expected.peer_uid
                    && p.link_id == expected.link_id
                    && p.alias == expected.alias
            })
            || (role == RadioRoleSetting::Host
                && (!expected.valid
                    || settings.safe_mode
                    || (readback
                        && (!settings.paired
                            || settings.role != control::RadioRole::Host
                            || settings.peer_uid != expected.peer_uid
                            || settings.link_id != expected.link_id))))
            || (readback
                && role == RadioRoleSetting::Local
                && settings.role != control::RadioRole::Local)
        {
            return Err(tr(
                "Route or peer changed. Refresh the slots.",
                "路由或对端已改变，请刷新槽位",
            )
            .into());
        }
        Ok(())
    };
    verify(probe, false)?;
    let op = control::OP_RADIO_SET_ROLE;
    let ack = probe
        .control(&[op, role as u8])
        .map_err(|e| e.to_string())?;
    control::parse_radio_simple_ack(op, &ack).map_err(|e| e.to_string())?;
    verify(probe, true)
}

fn query_radio_peers(probe: &mut Probe) -> Event {
    let res = match probe.radio_peers() {
        Ok((settings, summary, slots)) => Ok(RadioPanelData {
            cycle: probe.radio_cycle(None).map_err(|e| e.to_string()),
            settings,
            summary,
            slots,
        }),
        Err(e) => Err(e.to_string()),
    };
    Event::RadioPeers(res)
}

/// 保存或清除热点参数；成功时返回 true，探针随后重启。
fn wifi_apply(probe: &mut Probe, change: &WifiChange, send: &impl Fn(Event)) -> bool {
    let (result, cleared) = match change {
        WifiChange::Set { ssid, password } => (probe.wifi_set(ssid, password), false),
        WifiChange::Clear => (probe.wifi_clear(), true),
    };
    match result {
        Ok(()) => {
            send(Event::WifiApplied { cleared });
            true
        }
        Err(e) => {
            send(failed(
                Op::Wifi,
                trf!("Configuring Wi-Fi failed: {e}", "配置 Wi-Fi 失败：{e}"),
            ));
            false
        }
    }
}

fn poll_core(probe: &mut Probe) -> Event {
    Event::Core {
        cmd: None,
        status: cortex::status(probe).map_err(|e| e.to_string()),
    }
}

fn attach_target(probe: &mut Probe, clock: u32, send: &impl Fn(Event)) -> bool {
    match probe.connect(clock) {
        Ok(t) => {
            send(Event::Target(Ok(t.describe())));
            match cortex::info(probe) {
                Ok(i) => send(Event::CoreInfo(i.describe())),
                Err(e) => send(Event::CoreInfo(trf!(
                    "Cannot read CPUID ({e})",
                    "读不到 CPUID（{e}）"
                ))),
            }
            send(poll_core(probe));
            true
        }
        Err(e) => {
            probe.disconnect();
            send(Event::Target(Err(e.to_string())));
            false
        }
    }
}

/// 后台线程的主循环，直到界面关掉命令通道。`share_listen` 是共享为 USB DAP 时的监听地址。
pub fn run(
    rx: Receiver<Cmd>,
    tx: Sender<Event>,
    wake: impl Fn() + Clone + Send + 'static,
    share_listen: &str,
) {
    // 采样帧和统计不唤醒界面：界面采样时自己按固定帧率刷新
    let share_notify = {
        let (tx, wake) = (tx.clone(), wake.clone());
        move |ev: ShareEvent| {
            let _ = tx.send(Event::Share(ev));
            wake();
        }
    };
    let send = |ev: Event| {
        let quiet = matches!(
            ev,
            Event::Frames(_)
                | Event::Stats(_)
                | Event::Core {
                    cmd: None,
                    status: Ok(_)
                }
        );
        let _ = tx.send(ev);
        if !quiet {
            wake();
        }
    };
    let mut probe: Option<Probe> = None;
    let mut target_attached = false;
    let mut share: Option<Share> = None;
    let mut clock = 0u32;
    let mut pending: Option<Cmd> = None;
    loop {
        let cmd = match pending.take() {
            Some(c) => c,
            None => match rx.recv() {
                Ok(c) => c,
                Err(_) => return,
            },
        };
        if let Some(s) = share.take() {
            match cmd {
                Cmd::Share(true) => {
                    share = Some(s);
                    continue;
                }
                // 停止共享：探针交回来，重新连接目标（外部工具可能改过 SWD 时钟、断开过目标）
                Cmd::Share(false) => {
                    let mut p = s.stop();
                    send(Event::ShareStopped);
                    target_attached = attach_target(&mut p, clock, &send);
                    probe = Some(p);
                    continue;
                }
                // 连接别的探针或断开：先停掉共享，交回来的探针随之关闭
                Cmd::Connect(..) | Cmd::Disconnect => {
                    drop(s.stop());
                    target_attached = false;
                    send(Event::ShareStopped);
                }
                Cmd::ReconnectTarget(_) => {
                    share = Some(s);
                    let msg = tr(
                        "Sharing as USB DAP; stop sharing first",
                        "正在共享为 USB DAP，先停止共享",
                    );
                    send(Event::Target(Err(msg.into())));
                    continue;
                }
                Cmd::PollCore => {
                    share = Some(s);
                    continue;
                }
                other => {
                    share = Some(s);
                    let msg = tr(
                        "Sharing as USB DAP; stop sharing first",
                        "正在共享为 USB DAP，先停止共享",
                    );
                    send(match other {
                        Cmd::Core(c) => Event::Core {
                            cmd: Some(c),
                            status: Err(msg.into()),
                        },
                        Cmd::WifiStatus | Cmd::WifiApply(_) => failed(Op::Wifi, msg),
                        Cmd::RadioRefresh
                        | Cmd::RadioScan
                        | Cmd::RadioCycle(..)
                        | Cmd::RadioSelect(_)
                        | Cmd::RadioRoute(..)
                        | Cmd::RadioSetAlias(..)
                        | Cmd::RadioClear(_)
                        | Cmd::RadioPair(_) => failed(Op::Radio, msg),
                        Cmd::Start { .. } => failed(Op::Sample, msg),
                        _ => failed(Op::Read, msg),
                    });
                    continue;
                }
            }
        }
        match cmd {
            Cmd::Share(false) => {}
            Cmd::Share(true) => match probe.take() {
                Some(p) => {
                    match Share::start(p, Protocol::Usbip, share_listen, share_notify.clone()) {
                        Ok(s) => {
                            target_attached = false;
                            send(Event::Sharing {
                                attach: s.attach_hint(),
                                device: trf!(
                                    "{} ({})",
                                    "{}（{}）",
                                    s.device().product,
                                    s.device().serial
                                ),
                            });
                            share = Some(s);
                        }
                        Err((p, e)) => {
                            probe = Some(p);
                            send(failed(Op::Share, e.to_string()));
                        }
                    }
                }
                None => send(failed(Op::Share, not_connected())),
            },
            Cmd::Connect(conn, c) => {
                probe = None;
                target_attached = false;
                clock = c;
                let mut p = match open(&conn) {
                    Ok(p) => p,
                    Err(e) => {
                        send(failed(Op::Connect, e));
                        continue;
                    }
                };
                if let Err(e) = p.vendor_info() {
                    send(failed(
                        Op::Connect,
                        trf!("Connecting the probe failed: {e}", "连接探针失败：{e}"),
                    ));
                    continue;
                }
                match p.connect(c) {
                    Ok(t) => {
                        target_attached = true;
                        send(Event::Connected {
                            probe: p.describe(),
                            target: Ok(t.describe()),
                        });
                        match cortex::info(&mut p) {
                            Ok(i) => send(Event::CoreInfo(i.describe())),
                            Err(e) => send(Event::CoreInfo(trf!(
                                "Cannot read CPUID ({e})",
                                "读不到 CPUID（{e}）"
                            ))),
                        }
                        send(poll_core(&mut p));
                    }
                    Err(xrdap::Error::Busy(msg)) | Err(xrdap::Error::Io(msg)) => {
                        send(failed(
                            Op::Connect,
                            trf!("Connecting the target failed: {msg}", "连接目标失败：{msg}"),
                        ));
                        continue;
                    }
                    Err(e) => {
                        p.disconnect();
                        target_attached = false;
                        send(Event::Connected {
                            probe: p.describe(),
                            target: Err(e.to_string()),
                        });
                    }
                }
                send(wifi_status(&mut p));
                send(query_radio_peers(&mut p));
                probe = Some(p);
            }
            Cmd::ReconnectTarget(c) => {
                clock = c;
                match probe.as_mut() {
                    Some(p) => {
                        if target_attached {
                            p.disconnect();
                        }
                        target_attached = attach_target(p, clock, &send);
                    }
                    None => send(Event::Target(Err(not_connected().into()))),
                }
            }
            Cmd::Disconnect => {
                probe = None;
                target_attached = false;
                send(Event::Disconnected);
            }
            Cmd::Read(tag, targets) => match probe.as_mut() {
                Some(p) if target_attached => send(read_targets(p, tag, &targets)),
                Some(_) => send(failed(Op::Read, no_target())),
                None => send(failed(Op::Read, not_connected())),
            },
            Cmd::Write(target, bytes) => match probe.as_mut() {
                Some(p) if target_attached => send(write_target(p, &target, &bytes)),
                Some(_) => send(Event::WriteDone {
                    name: target.name,
                    ok: false,
                    text: no_target().into(),
                }),
                None => send(Event::WriteDone {
                    name: target.name,
                    ok: false,
                    text: not_connected().into(),
                }),
            },
            Cmd::Stop => send(Event::Stopped),
            Cmd::PollCore => {
                if target_attached {
                    if let Some(p) = probe.as_mut() {
                        send(poll_core(p));
                    }
                }
            }
            Cmd::Core(c) => match probe.as_mut() {
                Some(p) if target_attached => send(core_cmd(p, c)),
                Some(_) => send(Event::Core {
                    cmd: Some(c),
                    status: Err(no_target().into()),
                }),
                None => send(Event::Core {
                    cmd: Some(c),
                    status: Err(not_connected().into()),
                }),
            },
            Cmd::WifiStatus => match probe.as_mut() {
                Some(p) => send(wifi_status(p)),
                None => send(Event::WifiStatus(Err(not_connected().into()))),
            },
            Cmd::WifiApply(change) => match probe.as_mut() {
                Some(p) => {
                    // 探针马上重启，这个连接不能再用
                    if wifi_apply(p, &change, &send) {
                        probe = None;
                        target_attached = false;
                        send(Event::Disconnected);
                    }
                }
                None => send(failed(Op::Wifi, not_connected())),
            },
            Cmd::RadioRefresh => match probe.as_mut() {
                Some(p) => send(query_radio_peers(p)),
                None => send(Event::RadioPeers(Err(not_connected().into()))),
            },
            Cmd::RadioScan => match probe.as_mut() {
                Some(p) => {
                    let was_attached = target_attached;
                    if target_attached {
                        p.disconnect();
                        target_attached = false;
                    }
                    match p.radio_scan_peers(None) {
                        Ok(_) => {
                            if was_attached {
                                target_attached = attach_target(p, clock, &send);
                            }
                            send(query_radio_peers(p));
                        }
                        Err(e) => {
                            if was_attached {
                                target_attached = attach_target(p, clock, &send);
                            }
                            send(failed(Op::Radio, e.to_string()));
                        }
                    }
                }
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioCycle(mode, limit) => match probe.as_mut() {
                Some(p) => match p.radio_cycle(Some((mode, limit))) {
                    Ok(Some(_)) => send(query_radio_peers(p)),
                    Ok(None) => send(failed(
                        Op::Radio,
                        tr("Unsupported firmware", "固件不支持切换设置"),
                    )),
                    Err(e) => send(failed(Op::Radio, e.to_string())),
                },
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioRoute(role, expected) => match probe.as_mut() {
                Some(p) => {
                    if target_attached {
                        p.disconnect();
                        target_attached = false;
                    }
                    match set_radio_route(p, role, &expected) {
                        Ok(())
                            if matches!(role, RadioRoleSetting::Local | RadioRoleSetting::Host) =>
                        {
                            target_attached = attach_target(p, clock, &send);
                        }
                        Ok(()) => send(Event::Target(Err(
                            tr("Target detached", "已断开目标").into()
                        ))),
                        Err(e) => {
                            send(Event::Target(Err(e.clone())));
                            send(failed(Op::Radio, e));
                        }
                    }
                    send(query_radio_peers(p));
                }
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioSelect(slot) => match probe.as_mut() {
                Some(p) => {
                    if target_attached {
                        p.disconnect();
                        target_attached = false;
                    }
                    match p.radio_select_checked(&slot) {
                        Ok((selected, has_peer)) => {
                            if has_peer {
                                target_attached = attach_target(p, clock, &send);
                            } else {
                                send(Event::Target(Err(trf!(
                                    "Slot [{selected}] is empty",
                                    "槽位 [{selected}] 为空"
                                ))));
                            }
                            send(query_radio_peers(p));
                        }
                        Err(e) => {
                            send(Event::Target(Err(e.to_string())));
                            send(failed(Op::Radio, e.to_string()));
                        }
                    }
                }
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioSetAlias(slot, alias) => match probe.as_mut() {
                Some(p) => match p.radio_set_alias_checked(&slot, &alias) {
                    Ok(()) => send(query_radio_peers(p)),
                    Err(e) => send(failed(Op::Radio, e.to_string())),
                },
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioClear(slot) => match probe.as_mut() {
                Some(p) => match p.radio_clear_slot(slot) {
                    Ok(()) => {
                        let res = p.radio_peers();
                        if let Ok((_, ref summary, _)) = res {
                            let active_empty =
                                (summary.valid_mask & (1u8 << (summary.active_slot & 7))) == 0;
                            if active_empty {
                                if target_attached {
                                    p.disconnect();
                                    target_attached = false;
                                }
                                send(Event::Target(Err(tr(
                                    "Active radio slot is empty",
                                    "当前无线槽位为空",
                                )
                                .into())));
                            }
                        }
                        send(Event::RadioPeers(
                            res.map(|(settings, summary, slots)| RadioPanelData {
                                cycle: p.radio_cycle(None).map_err(|e| e.to_string()),
                                settings,
                                summary,
                                slots,
                            })
                            .map_err(|e| e.to_string()),
                        ));
                    }
                    Err(e) => send(failed(Op::Radio, e.to_string())),
                },
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::RadioPair(slot) => match probe.as_mut() {
                Some(p) => {
                    let was_attached = target_attached;
                    if target_attached {
                        p.disconnect();
                        target_attached = false;
                    }
                    match p.radio_pair(slot) {
                        Ok(()) => {
                            let start = std::time::Instant::now();
                            let deadline = start + Duration::from_secs(12);
                            let mut saw_running = false;
                            let mut fail_msg: Option<String> = None;
                            let mut paired_link_id = 0u32;
                            loop {
                                std::thread::sleep(Duration::from_millis(150));
                                match p.radio_settings() {
                                    Ok(st) if st.pair_state == RadioPairState::Running => {
                                        saw_running = true;
                                        if std::time::Instant::now() >= deadline {
                                            fail_msg =
                                                Some(tr("Pairing timed out", "配对超时").into());
                                            break;
                                        }
                                    }
                                    Ok(st) if st.pair_state == RadioPairState::Done => {
                                        paired_link_id = st.link_id;
                                        break;
                                    }
                                    Ok(st)
                                        if st.pair_state == RadioPairState::Idle
                                            && !saw_running
                                            && start.elapsed() < Duration::from_secs(1) =>
                                    {
                                        continue;
                                    }
                                    Ok(_) => {
                                        fail_msg = Some(
                                            tr(
                                                "Pairing finished without finding a peer",
                                                "配对结束，未找到对端",
                                            )
                                            .into(),
                                        );
                                        break;
                                    }
                                    Err(e) => {
                                        fail_msg = Some(e.to_string());
                                        break;
                                    }
                                }
                            }
                            if let Some(msg) = fail_msg {
                                send(failed(Op::Radio, msg));
                                if was_attached {
                                    send(Event::Target(Err(tr(
                                        "Target disconnected during pairing",
                                        "配对期间目标已断开",
                                    )
                                    .into())));
                                }
                            } else {
                                send(Event::RadioPaired {
                                    slot,
                                    link_id: paired_link_id,
                                });
                                target_attached = attach_target(p, clock, &send);
                            }
                            send(query_radio_peers(p));
                        }
                        Err(e) => {
                            send(failed(Op::Radio, e.to_string()));
                            if was_attached {
                                send(Event::Target(Err(tr(
                                    "Target disconnected while starting pairing",
                                    "开始配对时目标已断开",
                                )
                                .into())));
                            }
                        }
                    }
                }
                None => send(failed(Op::Radio, not_connected())),
            },
            Cmd::Start {
                targets,
                divs,
                period_us,
                stop_on_full,
            } => {
                let Some(p) = probe.as_mut() else {
                    send(failed(Op::Sample, not_connected()));
                    continue;
                };
                if !target_attached {
                    send(failed(Op::Sample, no_target()));
                    continue;
                }
                let vars = targets
                    .iter()
                    .zip(&divs)
                    .enumerate()
                    .map(|(i, (t, d))| Var {
                        item: t.item(i as u16),
                        div: *d,
                        phase: None,
                    })
                    .collect();
                let mut sampler = match Sampler::start(p, vars, period_us, stop_on_full) {
                    Ok(s) => s,
                    Err(e) => {
                        send(failed(
                            Op::Sample,
                            trf!("Starting sampling failed: {e}", "开始采样失败：{e}"),
                        ));
                        continue;
                    }
                };
                send(Event::Started {
                    phases: sampler.items().iter().map(|s| (s.div, s.phase)).collect(),
                });
                let interval = sampler.poll_interval().min(Duration::from_millis(20));
                let mut last_stats = std::time::Instant::now();
                let err = loop {
                    match rx.try_recv() {
                        Ok(Cmd::Write(t, b)) => send(write_target(sampler.probe_mut(), &t, &b)),
                        Ok(Cmd::Read(tag, targets)) => {
                            send(read_targets(sampler.probe_mut(), tag, &targets))
                        }
                        Ok(Cmd::PollCore) => send(poll_core(sampler.probe_mut())),
                        Ok(Cmd::Core(c)) => send(core_cmd(sampler.probe_mut(), c)),
                        Ok(Cmd::WifiStatus) => send(wifi_status(sampler.probe_mut())),
                        Ok(Cmd::RadioRefresh) => send(query_radio_peers(sampler.probe_mut())),
                        Ok(Cmd::Stop) => break None,
                        Ok(other) => {
                            // 连接、断开、重新开始、改 Wi-Fi：先停掉这次采样再处理
                            pending = Some(other);
                            break None;
                        }
                        Err(TryRecvError::Empty) => {}
                        Err(TryRecvError::Disconnected) => return,
                    }
                    match sampler.poll() {
                        Ok((frames, remaining)) => {
                            if !frames.is_empty() {
                                send(Event::Frames(frames));
                            }
                            if last_stats.elapsed() >= Duration::from_millis(250) {
                                last_stats = std::time::Instant::now();
                                send(Event::Stats(sampler.stats()));
                            }
                            if remaining == 0 {
                                if !sampler.sampling_on_probe() {
                                    break Some(
                                        tr(
                                            "Sampling on the probe has stopped (session ended)",
                                            "探针上的采样已经停止（会话结束）",
                                        )
                                        .into(),
                                    );
                                }
                                std::thread::sleep(interval);
                            }
                        }
                        Err(e) => break Some(trf!("Sampling interrupted: {e}", "采样中断：{e}")),
                    }
                };
                match sampler.stop() {
                    Ok(rest) if !rest.is_empty() => send(Event::Frames(rest)),
                    _ => {}
                }
                send(Event::Stats(sampler.stats()));
                drop(sampler);
                if let Some(e) = err {
                    send(failed(Op::Sample, e));
                }
                send(Event::Stopped);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;

    fn next(rx: &Receiver<Event>, want: impl Fn(&Event) -> bool) -> Event {
        loop {
            let ev = rx
                .recv_timeout(Duration::from_secs(5))
                .expect("没有等到事件");
            if want(&ev) {
                return ev;
            }
        }
    }

    /// 后台线程连到一个新的模拟探针（TCP），共享时监听本机的空闲端口。
    fn start() -> (Sender<Cmd>, Receiver<Event>, std::thread::JoinHandle<()>) {
        let (cmd_tx, cmd_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let worker = std::thread::spawn(move || run(cmd_rx, ev_tx, || {}, "127.0.0.1:0"));
        let spec = xrdap_sim::Sim::new().serve_tcp().to_string();
        cmd_tx
            .send(Cmd::Connect(Conn { spec, baud: None }, 4_000_000))
            .unwrap();
        next(&ev_rx, |e| matches!(e, Event::Connected { .. }));
        (cmd_tx, ev_rx, worker)
    }

    #[test]
    fn share_blocks_other_commands_and_gives_probe_back() {
        xrdap::lang::set_chinese(true);
        let (cmd_tx, ev_rx, worker) = start();
        cmd_tx.send(Cmd::Share(true)).unwrap();
        match next(&ev_rx, |e| {
            matches!(e, Event::Sharing { .. } | Event::Failed { .. })
        }) {
            Event::Sharing { attach, .. } => assert!(attach.contains("attach -r 127.0.0.1")),
            _ => panic!("共享没有开始"),
        }
        cmd_tx.send(Cmd::PollCore).unwrap();
        cmd_tx.send(Cmd::Core(CoreCmd::Halt)).unwrap();
        // 共享期间内核命令不执行，结果里说明原因
        next(
            &ev_rx,
            |e| matches!(e, Event::Core { cmd: Some(_), status: Err(m) } if m.contains("共享")),
        );
        cmd_tx.send(Cmd::Share(false)).unwrap();
        next(&ev_rx, |e| matches!(e, Event::ShareStopped));
        // 探针回到后台线程：内核命令能执行
        cmd_tx.send(Cmd::Core(CoreCmd::Halt)).unwrap();
        next(&ev_rx, |e| {
            matches!(
                e,
                Event::Core {
                    cmd: Some(_),
                    status: Ok(_)
                }
            )
        });
        drop(cmd_tx);
        worker.join().unwrap();
    }

    /// 共享期间断开：先停掉共享，再照常断开（命令落到后面的处理里，不会丢）。
    #[test]
    fn disconnect_while_sharing_stops_share_then_disconnects() {
        let (cmd_tx, ev_rx, worker) = start();
        cmd_tx.send(Cmd::Share(true)).unwrap();
        next(&ev_rx, |e| matches!(e, Event::Sharing { .. }));
        cmd_tx.send(Cmd::Disconnect).unwrap();
        next(&ev_rx, |e| matches!(e, Event::ShareStopped));
        next(&ev_rx, |e| matches!(e, Event::Disconnected));
        drop(cmd_tx);
        worker.join().unwrap();
    }

    /// 失败事件标明是哪一类操作：Wi-Fi 保存失败只结束 Wi-Fi 的操作，连接还在。
    #[test]
    fn failed_wifi_set_is_reported_as_wifi_and_keeps_connection() {
        let (cmd_tx, ev_rx, worker) = start();
        next(&ev_rx, |e| matches!(e, Event::WifiStatus(Ok(_))));
        // 密码不足 8 字节（协议文档 3.7）
        cmd_tx
            .send(Cmd::WifiApply(WifiChange::Set {
                ssid: "lab".into(),
                password: "short".into(),
            }))
            .unwrap();
        next(&ev_rx, |e| matches!(e, Event::Failed { op: Op::Wifi, .. }));
        cmd_tx.send(Cmd::Core(CoreCmd::Halt)).unwrap();
        next(&ev_rx, |e| {
            matches!(
                e,
                Event::Core {
                    cmd: Some(_),
                    status: Ok(_)
                }
            )
        });
        drop(cmd_tx);
        worker.join().unwrap();
    }

    /// 协议文档 3.1：另一条链路正在采样时，连接失败并显示探针正在采样。
    #[test]
    fn connect_reports_sampling_on_another_link() {
        xrdap::lang::set_chinese(true);
        let sim = xrdap_sim::Sim::new();
        let mut other = Probe::new(Box::new(sim.link()), TIMEOUT);
        other.connect(4_000_000).unwrap();
        let item = xrdap::raw::vendor::SubItem {
            item: xrdap::Item::direct(0, 4, 0x2000_0000),
            div: 1,
            phase: 0,
        };
        other.sub_start(1000, 0, &[item]).unwrap();
        let (cmd_tx, cmd_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let worker = std::thread::spawn(move || run(cmd_rx, ev_tx, || {}, "127.0.0.1:0"));
        let spec = sim.serve_tcp().to_string();
        cmd_tx
            .send(Cmd::Connect(Conn { spec, baud: None }, 4_000_000))
            .unwrap();
        next(
            &ev_rx,
            |e| matches!(e, Event::Failed { op: Op::Connect, msg } if msg.contains("探针正在采样")),
        );
        drop(cmd_tx);
        worker.join().unwrap();
    }

    #[test]
    fn connect_succeeds_without_target_and_reconnect_attaches() {
        let sim = xrdap_sim::Sim::new();
        sim.set_target_present(false);
        let (cmd_tx, cmd_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let worker = std::thread::spawn(move || run(cmd_rx, ev_tx, || {}, "127.0.0.1:0"));
        let spec = sim.serve_tcp().to_string();
        cmd_tx
            .send(Cmd::Connect(Conn { spec, baud: None }, 4_000_000))
            .unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Connected { .. })),
            Event::Connected { target: Err(_), .. }
        ));
        next(&ev_rx, |e| matches!(e, Event::WifiStatus(Ok(_))));

        cmd_tx.send(Cmd::WifiStatus).unwrap();
        next(&ev_rx, |e| matches!(e, Event::WifiStatus(Ok(_))));

        sim.set_target_present(true);
        cmd_tx.send(Cmd::ReconnectTarget(4_000_000)).unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Target(_))),
            Event::Target(Ok(t)) if t.contains("DPIDR")
        ));
        next(&ev_rx, |e| matches!(e, Event::CoreInfo(_)));
        next(&ev_rx, |e| {
            matches!(
                e,
                Event::Core {
                    cmd: None,
                    status: Ok(_)
                }
            )
        });
        drop(cmd_tx);
        worker.join().unwrap();
    }

    #[test]
    fn radio_select_reconnects_target_on_new_slot() {
        let sim = xrdap_sim::Sim::new();
        let mut slot_has_target = [false; 8];
        slot_has_target[1] = true;
        sim.enable_radio_slots(0, 0b0000_0011, slot_has_target);
        let (cmd_tx, cmd_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let worker = std::thread::spawn(move || run(cmd_rx, ev_tx, || {}, "127.0.0.1:0"));
        let spec = sim.serve_tcp().to_string();
        cmd_tx
            .send(Cmd::Connect(Conn { spec, baud: None }, 4_000_000))
            .unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Connected { .. })),
            Event::Connected { target: Err(_), .. }
        ));
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::RadioPeers(_))),
            Event::RadioPeers(Ok(d)) if d.summary.active_slot == 0
        ));

        cmd_tx.send(Cmd::RadioCycle(2, 3)).unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::RadioPeers(_))),
            Event::RadioPeers(Ok(d)) if d.cycle==Ok(Some((2,3))) && d.summary.active_slot==0
        ));
        cmd_tx.send(Cmd::RadioRefresh).unwrap();
        let Event::RadioPeers(Ok(snapshot)) = next(&ev_rx, |e| matches!(e, Event::RadioPeers(_)))
        else {
            panic!("missing peers")
        };
        let mut stale = snapshot.slots[1].clone();
        stale.link_id ^= 1;
        cmd_tx
            .send(Cmd::RadioSetAlias(stale.clone(), "test".into()))
            .unwrap();
        next(&ev_rx, |e| matches!(e, Event::Failed { op: Op::Radio, .. }));
        cmd_tx.send(Cmd::RadioSelect(stale)).unwrap();
        next(&ev_rx, |e| matches!(e, Event::Failed { .. }));
        cmd_tx
            .send(Cmd::RadioSelect(snapshot.slots[1].clone()))
            .unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Target(_))),
            Event::Target(Ok(t)) if t.contains("DPIDR")
        ));
        next(&ev_rx, |e| matches!(e, Event::CoreInfo(_)));
        next(&ev_rx, |e| {
            matches!(
                e,
                Event::Core {
                    cmd: None,
                    status: Ok(_)
                }
            )
        });
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::RadioPeers(_))),
            Event::RadioPeers(Ok(d)) if d.summary.active_slot == 1
        ));

        cmd_tx
            .send(Cmd::RadioSelect(snapshot.slots[2].clone()))
            .unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Target(_))),
            Event::Target(Err(_))
        ));
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::RadioPeers(_))),
            Event::RadioPeers(Ok(d)) if d.summary.active_slot == 2
        ));

        drop(cmd_tx);
        worker.join().unwrap();
    }

    #[test]
    fn radio_scan_detaches_and_reattaches_target() {
        let sim = xrdap_sim::Sim::new();
        let mut slot_has_target = [false; 8];
        slot_has_target[0] = true;
        sim.enable_radio_slots(0, 0b0000_0001, slot_has_target);
        let (cmd_tx, cmd_rx) = channel();
        let (ev_tx, ev_rx) = channel();
        let worker = std::thread::spawn(move || run(cmd_rx, ev_tx, || {}, "127.0.0.1:0"));
        let spec = sim.serve_tcp().to_string();
        cmd_tx
            .send(Cmd::Connect(Conn { spec, baud: None }, 4_000_000))
            .unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Connected { .. })),
            Event::Connected { target: Ok(_), .. }
        ));
        next(&ev_rx, |e| matches!(e, Event::RadioPeers(Ok(_))));

        cmd_tx.send(Cmd::RadioScan).unwrap();
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::Target(_))),
            Event::Target(Ok(t)) if t.contains("DPIDR")
        ));
        assert!(matches!(
            next(&ev_rx, |e| matches!(e, Event::RadioPeers(_))),
            Event::RadioPeers(Ok(d)) if d.summary.online_mask == 0b0000_0001
        ));

        drop(cmd_tx);
        worker.join().unwrap();
    }
}
