//! uart：通过控制口 `kOpUartConfig (0x41)` 查询/配置 UART 参数，或直连探针的 Raw TCP 3242
//! 无线串口字节流进行双向收发（兼容终端交互和标准输入/输出管道）。

use std::io::{Read, Write};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use clap::Args;
use xrdap::addr::{Addr, Spec};
use xrdap::dap::Probe;
use xrdap::discover::{self, ProbeEntry};
use xrdap::lang::tr;
use xrdap::raw::control::{
    UartConfig, UartConfigReply, UartParity, UartStopBits, UART_LINE_DTR, UART_LINE_RTS,
    UART_MAX_BAUD, UART_MIN_BAUD,
};
use xrdap::raw::transport::tcp;
use xrdap::uart::{self, BridgeExit, UartTcp};
use xrdap::{trf, Error};

use super::connect::{open_probe, ProbeOpts};
use super::CliResult;

/// `xrdap uart` 命令选项。
#[derive(Args, Debug, Clone)]
#[command(next_help_heading = tr("Options", "选项"))]
pub struct UartOpts {
    #[arg(short = 'p', long, value_name = tr("PROBE", "探针"), help = tr(
        "Probe for control-port UART configuration or mDNS serial lookup (serial number or its \
         last digits, usb, COM3, 192.0.2.10, xrdap-aabbcc.local)",
        "用于控制口配置或按序列号查找局域网串口的探针（序列号或末尾几位、usb、COM3、\
         192.0.2.10、xrdap-aabbcc.local）",
    ))]
    pub probe: Option<String>,

    #[arg(long, value_name = tr("IP[:PORT]", "IP[:端口]"), help = tr(
        "Direct Raw TCP UART address (default port 3242); skips mDNS discovery",
        "直连无线串口 Raw TCP 地址（默认端口 3242），不经过 mDNS 发现",
    ))]
    pub addr: Option<String>,

    #[arg(long, value_parser = parse_baud, value_name = tr("BAUD", "波特率"), help = tr(
        "Target UART baud rate (300 to 10000000), sent via control op 0x41",
        "目标串口波特率（300 到 10000000），经控制口 0x41 下发",
    ))]
    pub baud: Option<u32>,

    #[arg(long, value_parser = parse_data_bits, value_name = tr("BITS", "数据位"), help = tr(
        "Target UART data bits: 5, 6, 7 or 8",
        "目标串口数据位：5、6、7 或 8",
    ))]
    pub data_bits: Option<u8>,

    #[arg(long, value_parser = parse_parity, value_name = tr("PARITY", "校验"), help = tr(
        "Target UART parity: none, odd, even, mark or space",
        "目标串口校验位：none、odd、even、mark 或 space",
    ))]
    pub parity: Option<UartParity>,

    #[arg(long, value_parser = parse_stop_bits, value_name = tr("BITS", "停止位"), help = tr(
        "Target UART stop bits: 1, 1.5 or 2",
        "目标串口停止位：1、1.5 或 2",
    ))]
    pub stop_bits: Option<UartStopBits>,

    #[arg(long, help = tr(
        "Query or apply UART configuration via control op 0x41 only; do not open TCP 3242",
        "只通过控制口 0x41 查询或下发串口参数，不连接 TCP 3242 字节流",
    ))]
    pub config_only: bool,

    #[arg(long, help = tr(
        "Forward control op 0x41 over radio (0x30) to the paired remote probe",
        "经无线链路（0x30）将 0x41 串口配置转发给配对的远端探针",
    ))]
    pub remote: bool,

    #[arg(long, value_name = tr("BAUD", "波特率"), help = tr(
        "Serial DAP transport baud rate when -p names a serial port",
        "-p 指定串口探针时的 DAP 串口波特率",
    ))]
    pub probe_baud: Option<u32>,

    #[arg(
        long,
        default_value_t = 2000,
        hide_default_value = true,
        value_name = tr("MS", "毫秒"),
        help = tr(
            "Timeout for control requests and TCP connect, in milliseconds (default 2000)",
            "控制请求和 TCP 连接超时，毫秒（默认 2000）",
        )
    )]
    pub timeout_ms: u64,
}

impl UartOpts {
    fn has_config_change(&self) -> bool {
        self.baud.is_some()
            || self.data_bits.is_some()
            || self.parity.is_some()
            || self.stop_bits.is_some()
    }

    fn probe_opts(&self, probe: Option<String>) -> ProbeOpts {
        ProbeOpts {
            probe,
            baud: self.probe_baud,
            timeout_ms: self.timeout_ms,
        }
    }
}

fn parse_baud(s: &str) -> Result<u32, String> {
    let v: u32 = s.trim().parse().map_err(|_| {
        trf!(
            "Baud rate {s:?} is not a valid integer",
            "波特率 {s:?} 不是有效整数"
        )
    })?;
    if !(UART_MIN_BAUD..=UART_MAX_BAUD).contains(&v) {
        return Err(trf!(
            "UART baud rate {v} is out of range ({UART_MIN_BAUD} to {UART_MAX_BAUD})",
            "UART 波特率 {v} 超出范围（{UART_MIN_BAUD} 到 {UART_MAX_BAUD}）"
        ));
    }
    Ok(v)
}

fn parse_data_bits(s: &str) -> Result<u8, String> {
    let v: u8 = s.trim().parse().map_err(|_| {
        trf!(
            "Data bits {s:?} is not valid (expected 5, 6, 7, or 8)",
            "数据位 {s:?} 不合法（应为 5、6、7 或 8）"
        )
    })?;
    if !(5..=8).contains(&v) {
        return Err(trf!(
            "Data bits {v} is not valid (expected 5, 6, 7, or 8)",
            "数据位 {v} 不合法（应为 5、6、7 或 8）"
        ));
    }
    Ok(v)
}

fn parse_parity(s: &str) -> Result<UartParity, String> {
    UartParity::parse(s).map_err(|e| e.to_string())
}

fn parse_stop_bits(s: &str) -> Result<UartStopBits, String> {
    UartStopBits::parse(s).map_err(|e| e.to_string())
}

/// 运行 `xrdap uart`（标准输入版）。
pub fn cmd_uart(
    opts: &UartOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
    stop: &AtomicBool,
) -> CliResult {
    cmd_uart_with_input(opts, std::io::stdin(), out, err, stop)
}

/// 运行 `xrdap uart`，输入流可替换以便测试。
pub fn cmd_uart_with_input<R: Read + Send + 'static>(
    opts: &UartOpts,
    input: R,
    out: &mut dyn Write,
    err: &mut dyn Write,
    stop: &AtomicBool,
) -> CliResult {
    if opts.config_only {
        let probe_spec = opts.probe.clone().or_else(|| {
            opts.addr
                .as_deref()
                .map(|a| uart::replace_port(a, tcp::DEFAULT_PORT))
        });
        let mut probe = open_probe(&opts.probe_opts(probe_spec), err)?;
        apply_or_query_config(&mut probe, opts, out)?;
        return Ok(());
    }

    let timeout = Duration::from_millis(opts.timeout_ms);
    let (ctrl_spec, uart_addr) = resolve_endpoints(opts, timeout)?;

    if opts.has_config_change() {
        let mut probe = open_probe(&opts.probe_opts(ctrl_spec), err)?;
        apply_or_query_config(&mut probe, opts, err)?;
        // 显式释放控制连接后再连 Raw TCP 串口
        drop(probe);
    }

    let client = UartTcp::connect(&uart_addr, timeout)?;
    writeln!(
        err,
        "{}",
        trf!(
            "Connected to UART TCP {} (press Ctrl-C to stop)",
            "已连接无线串口 TCP {}（按 Ctrl-C 退出）",
            client.peer()
        )
    )?;
    let stats = client.bridge(input, out, stop)?;
    match stats.exit {
        BridgeExit::PeerClosed => writeln!(
            err,
            "{}",
            trf!(
                "UART TCP disconnected (tx {} B, rx {} B)",
                "无线串口 TCP 已断开（发 {} B，收 {} B）",
                stats.tx_bytes,
                stats.rx_bytes
            )
        )?,
        BridgeExit::Stopped => writeln!(
            err,
            "{}",
            trf!(
                "Stopped (tx {} B, rx {} B)",
                "已停止（发 {} B，收 {} B）",
                stats.tx_bytes,
                stats.rx_bytes
            )
        )?,
    }
    Ok(())
}

/// 解析控制口探针说明与 Raw TCP 无线串口地址。
fn resolve_endpoints(
    opts: &UartOpts,
    discover_time: Duration,
) -> CliResult<(Option<String>, String)> {
    if let Some(addr) = &opts.addr {
        let uart_addr = uart::with_default_port(addr);
        let ctrl_spec = opts
            .probe
            .clone()
            .or_else(|| Some(uart::replace_port(addr, tcp::DEFAULT_PORT)));
        return Ok((ctrl_spec, uart_addr));
    }

    let spec = Spec::parse(opts.probe.as_deref().unwrap_or(""));
    match spec {
        Spec::Addr(Addr::Tcp { host }) => {
            let uart_addr = uart::replace_port(&host, uart::DEFAULT_PORT);
            Ok((opts.probe.clone(), uart_addr))
        }
        Spec::Auto => {
            let found = discover::group(discover::mdns(discover_time.min(Duration::from_millis(1500)))?);
            let lan: Vec<ProbeEntry> = found
                .into_iter()
                .filter(|p| p.uart_addr().is_some())
                .collect();
            select_lan_probe(None, &lan)
        }
        Spec::Serial(sn) => {
            let found = discover::group(discover::mdns(discover_time.min(Duration::from_millis(1500)))?);
            let lan: Vec<ProbeEntry> = found
                .into_iter()
                .filter(|p| p.matches(&sn) && p.uart_addr().is_some())
                .collect();
            select_lan_probe(Some(&sn), &lan)
        }
        Spec::Addr(Addr::Usb { .. } | Addr::Serial { .. }) => Err(Error::usage(tr(
            "Raw TCP wireless UART requires a Wi-Fi probe on the LAN; pass --addr <ip[:port]> or --config-only",
            "Raw TCP 无线串口需要局域网 Wi-Fi 探针；请指定 --addr <ip[:端口]>，或加 --config-only 仅下发配置",
        ))
        .into()),
    }
}

fn select_lan_probe(
    serial: Option<&str>,
    probes: &[ProbeEntry],
) -> CliResult<(Option<String>, String)> {
    match probes {
        [one] => {
            let uart_addr = one.uart_addr().expect("已筛选含 TCP 链接");
            let ctrl_spec = one.tcp_link().map(|l| l.addr.spec());
            Ok((ctrl_spec, uart_addr))
        }
        [] => match serial {
            Some(sn) => Err(Error::Select(trf!(
                "No Wi-Fi probe with serial number {sn} found on the LAN; pass --addr <ip[:port]> directly",
                "局域网上没有找到序列号为 {sn} 的 Wi-Fi 探针；可直接用 --addr <ip[:端口]> 连接"
            ))
            .into()),
            None => Err(Error::Select(
                tr(
                    "No Wi-Fi probe found on the LAN via mDNS; pass --addr <ip[:port]> or --config-only",
                    "局域网 mDNS 未发现 Wi-Fi 探针；请用 --addr <ip[:端口]> 直连，或加 --config-only",
                )
                .into(),
            )
            .into()),
        },
        many => {
            let names: Vec<String> = many
                .iter()
                .map(|p| {
                    format!(
                        "{} ({})",
                        p.serial.as_deref().unwrap_or("?"),
                        p.uart_addr().unwrap_or_default()
                    )
                })
                .collect();
            Err(Error::Select(trf!(
                "Found {} Wi-Fi probes on the LAN: {}; select one with -p or --addr",
                "局域网上找到 {} 块 Wi-Fi 探针：{}；请用 -p 或 --addr 指定",
                many.len(),
                names.join(tr(", ", "，"))
            ))
            .into())
        }
    }
}

fn apply_or_query_config(
    probe: &mut Probe,
    opts: &UartOpts,
    out: &mut dyn Write,
) -> CliResult<UartConfigReply> {
    let reply = if opts.has_config_change() {
        let base = if opts.remote {
            probe.remote_uart_config()?
        } else {
            probe.uart_config()?
        }
        .config;
        let cfg = UartConfig {
            baud: opts.baud.unwrap_or(base.baud),
            data_bits: opts.data_bits.unwrap_or(base.data_bits),
            parity: opts.parity.unwrap_or(base.parity),
            stop_bits: opts.stop_bits.unwrap_or(base.stop_bits),
            line_state: base.line_state,
        };
        if opts.remote {
            probe.set_remote_uart_config(&cfg)?
        } else {
            probe.set_uart_config(&cfg)?
        }
    } else if opts.remote {
        probe.remote_uart_config()?
    } else {
        probe.uart_config()?
    };

    print_uart_config(&reply, opts.remote, out)?;
    Ok(reply)
}

fn print_uart_config(reply: &UartConfigReply, remote: bool, out: &mut dyn Write) -> CliResult {
    let mut flags = Vec::new();
    if reply.active() {
        flags.push(tr("active", "活动"));
    }
    if reply.remote() {
        flags.push(tr("remote", "远端"));
    }
    if reply.sync_pending() {
        flags.push(tr("sync-pending", "同步中"));
    }
    let flag_text = if flags.is_empty() {
        tr("none", "无").to_string()
    } else {
        flags.join(tr(", ", "、"))
    };
    let dtr = u8::from(reply.config.line_state & UART_LINE_DTR != 0);
    let rts = u8::from(reply.config.line_state & UART_LINE_RTS != 0);
    let scope = if remote {
        tr("Remote UART", "远端串口")
    } else {
        tr("UART", "串口")
    };
    writeln!(
        out,
        "{}",
        trf!(
            "{scope}: {}, DTR={dtr} RTS={rts}, flags {flag_text} (0x{:02X})",
            "{scope}：{}，DTR={dtr} RTS={rts}，状态 {flag_text}（0x{:02X}）",
            reply.config.summary(),
            reply.flags
        )
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_parsers_validate_ranges() {
        assert_eq!(parse_baud("115200").unwrap(), 115_200);
        assert_eq!(parse_baud("300").unwrap(), 300);
        assert_eq!(parse_baud("10000000").unwrap(), 10_000_000);
        assert!(parse_baud("299").is_err());
        assert!(parse_baud("10000001").is_err());
        assert!(parse_baud("abc").is_err());

        for b in ["5", "6", "7", "8"] {
            assert!(parse_data_bits(b).is_ok());
        }
        assert!(parse_data_bits("4").is_err());
        assert!(parse_data_bits("9").is_err());

        assert_eq!(parse_parity("none").unwrap(), UartParity::None);
        assert_eq!(parse_parity("E").unwrap(), UartParity::Even);
        assert!(parse_parity("bad").is_err());

        assert_eq!(parse_stop_bits("1").unwrap(), UartStopBits::One);
        assert_eq!(parse_stop_bits("1.5").unwrap(), UartStopBits::OnePointFive);
        assert_eq!(parse_stop_bits("2").unwrap(), UartStopBits::Two);
        assert!(parse_stop_bits("3").is_err());
    }
}
