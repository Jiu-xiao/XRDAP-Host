//! 探针本身的命令：list、info、wifi，以及内核的停住、继续、复位。

use std::io::{BufRead, Write};

use xrdap::addr::Addr;
use xrdap::cortex::{self, AfterReset};
use xrdap::dap::{self, Probe};
use xrdap::discover::{self, ProbeEntry};

use xrdap::lang::tr;
use xrdap::trf;

use super::{CliResult, CoreOp, WifiCmd};

/// 列出探针。`ask_serial` 为 false 时不打开任何串口，只列出可能接着探针的串口。
pub fn cmd_list(ask_serial: bool, out: &mut dyn Write) -> CliResult {
    let probes = discover::group(discover::find(&discover::Options {
        ask_serial,
        ..Default::default()
    }));
    if probes.is_empty() {
        writeln!(out, "{}", tr("No probe found", "没有找到探针"))?;
    }
    write!(out, "{}", table(&probes))?;
    let listed: Vec<&Addr> = probes
        .iter()
        .flat_map(|p| &p.links)
        .map(|l| &l.addr)
        .collect();
    let unchecked: Vec<_> = discover::serial_ports()
        .into_iter()
        .filter(|s| {
            !listed.contains(&&Addr::Serial {
                port: s.port.clone(),
            })
        })
        .collect();
    if !unchecked.is_empty() {
        if ask_serial {
            writeln!(
                out,
                "{}",
                tr("Serial ports that did not answer:", "没有应答的串口：")
            )?;
        } else {
            writeln!(
                out,
                "{}",
                tr(
                    "Serial ports not opened to check (connect one with -p PORT, or open and ask                      each with xrdap list --ask-serial):",
                    "没有打开检查的串口（用 -p 串口名 连接，或 xrdap list --ask-serial 逐个打开询问）："
                )
            )?;
        }
        for s in unchecked {
            writeln!(out, "    {}  {}", s.port, s.chip.name())?;
        }
    }
    Ok(())
}

/// 每块探针一行序列号和产品，下面每行一个连接和选它时 -p 的写法。
fn table(probes: &[ProbeEntry]) -> String {
    let mut s = String::new();
    for p in probes {
        s.push_str(&format!(
            "{}  {}
",
            p.serial
                .as_deref()
                .unwrap_or(tr("(no serial number)", "（没有序列号）")),
            p.product.as_deref().unwrap_or("")
        ));
        for l in &p.links {
            let note = l
                .note
                .as_deref()
                .map(|n| trf!(" ({n})", "（{n}）"))
                .unwrap_or_default();
            s.push_str(&format!(
                "    {}{note}    -p {}
",
                l.addr,
                l.addr.spec()
            ));
        }
    }
    s
}

/// 探针信息；`clock` 不为 None 时再按这个 SWD 时钟连接目标。
pub fn cmd_info(probe: &mut Probe, clock: Option<u32>, out: &mut dyn Write) -> CliResult {
    writeln!(out, "{}", trf!("Link: {}", "连接：{}", probe.describe()))?;
    let packet = probe.query_packet_size()?;
    let id = probe.identity()?;
    let vendor_name = id.vendor.unwrap_or_default();
    let product = id.product.unwrap_or_default();
    let serial = id.serial.unwrap_or_else(|| "?".into());
    let fw = id.firmware.unwrap_or_else(|| "?".into());
    let proto = id.protocol.unwrap_or_else(|| "?".into());
    let count = probe
        .dap_info(dap::ID_PACKET_COUNT)
        .ok()
        .and_then(|d| d.first().copied())
        .unwrap_or(1);
    writeln!(
        out,
        "{}",
        trf!(
            "Probe: {vendor_name} {product}, serial number {serial}, firmware {fw}",
            "探针：{vendor_name} {product}，序列号 {serial}，固件 {fw}"
        )
    )?;
    writeln!(
        out,
        "{}",
        trf!(
            "CMSIS-DAP: {proto}, packet size {packet} bytes, at most {count} packets in flight",
            "CMSIS-DAP：{proto}，包长 {packet} 字节，最多 {count} 个包在途"
        )
    )?;
    match probe.vendor_info() {
        Ok(info) => {
            writeln!(
                out,
                "{}",
                trf!(
                    "Vendor extension: version {}, features {} (0x{:02X})",
                    "厂商扩展：版本 {}，功能 {}（0x{:02X}）",
                    info.version,
                    info.feature_names().join(tr(", ", "、")),
                    info.features
                )
            )?;
            writeln!(
                out,
                "{}",
                trf!(
                    "  At most {} items per request, at most {} pointer levels, sampling buffer {} bytes",
                    "  每次最多 {} 个条目，最多 {} 级指针，采样缓冲 {} 字节",
                    info.max_items,
                    info.max_depth,
                    info.ring_bytes
                )
            )?;
            writeln!(
                out,
                "{}",
                trf!(
                    "  Probe time {:.6} s",
                    "  探针时间 {:.6} s",
                    info.probe_time_us as f64 / 1e6
                )
            )?;
        }
        Err(e) => writeln!(
            out,
            "{}",
            trf!(
                "Vendor extension: not available ({e})",
                "厂商扩展：不可用（{e}）"
            )
        )?,
    }
    if let Some(clock) = clock {
        match probe.connect(clock) {
            Ok(t) => {
                writeln!(
                    out,
                    "{}",
                    trf!(
                        "Target: {}, SWD clock {clock} Hz",
                        "目标：{}，SWD 时钟 {clock} Hz",
                        t.describe()
                    )
                )?;
                let core = cortex::info(probe).map(|i| i.describe());
                let state = cortex::status(probe);
                match (core, state) {
                    (Ok(c), Ok(st)) => writeln!(
                        out,
                        "{}",
                        trf!(
                            "Core: {c}, {} (DHCSR 0x{:08X})",
                            "内核：{c}，{}（DHCSR 0x{:08X}）",
                            st.state.text(),
                            st.dhcsr
                        )
                    )?,
                    (Err(e), _) | (_, Err(e)) => writeln!(
                        out,
                        "{}",
                        trf!("Core: cannot be read ({e})", "内核：读不到（{e}）")
                    )?,
                }
            }
            Err(e) => writeln!(
                out,
                "{}",
                trf!("Target: connection failed ({e})", "目标：连接失败（{e}）")
            )?,
        }
    }
    Ok(())
}

/// 查询并打印探针诊断统计（控制口 `kOpDiag = 0x40`；`remote` 为 true 时经 `0x30` 转发）。
pub fn cmd_diag(probe: &mut Probe, remote: bool, out: &mut dyn Write) -> CliResult {
    let d = if remote {
        probe.remote_diag()?
    } else {
        probe.diag()?
    };
    let target = if remote {
        trf!(
            "{} (remote via 0x30)",
            "{}（经 0x30 转发远端）",
            probe.describe()
        )
    } else {
        probe.describe()
    };
    writeln!(out, "{}", trf!("Link: {target}", "连接：{target}"))?;
    let flags = d.flag_names();
    let flag_text = if flags.is_empty() {
        tr("none", "无").to_string()
    } else {
        flags.join(tr(", ", "、"))
    };
    writeln!(
        out,
        "{}",
        trf!(
            "Flags: {flag_text} (0x{:02X})",
            "状态：{flag_text}（0x{:02X}）",
            d.flags
        )
    )?;
    writeln!(
        out,
        "{}",
        trf!(
            "Heap: free {} B, min {} B",
            "堆：空闲 {} B，最低 {} B",
            d.free_heap,
            d.min_free_heap
        )
    )?;
    writeln!(
        out,
        "{}",
        trf!(
            "Uptime: {:.3} s ({} ms)",
            "运行时间：{:.3} s（{} ms）",
            d.uptime_ms as f64 / 1000.0,
            d.uptime_ms
        )
    )?;
    writeln!(
        out,
        "{}",
        trf!(
            "Radio: tx {}, rx {}, err {}",
            "射频：发 {}，收 {}，错 {}",
            d.radio_tx,
            d.radio_rx,
            d.radio_err
        )
    )?;
    writeln!(
        out,
        "{}",
        trf!(
            "UART: tx {} B, rx {} B, tx_drop {} B, rx_drop {} B, retries {}",
            "串口：发 {} B，收 {} B，发丢 {} B，收丢 {} B，重传 {}",
            d.uart_tx_bytes,
            d.uart_rx_bytes,
            d.uart_tx_drop,
            d.uart_rx_drop,
            d.uart_retries
        )
    )?;
    Ok(())
}

/// Wi-Fi 的查询、保存、清除。`input` 是 `--password-stdin` 读密码的地方。
pub fn cmd_wifi(
    probe: &mut Probe,
    op: &WifiCmd,
    input: &mut dyn BufRead,
    out: &mut dyn Write,
) -> CliResult {
    match op {
        WifiCmd::Status { .. } => {
            let st = probe.wifi_status()?;
            writeln!(out, "{}", st.describe())?;
            writeln!(out, "{}", st.history())?;
        }
        WifiCmd::Set {
            ssid,
            password,
            password_stdin,
            ..
        } => {
            let password = match (password, password_stdin) {
                (_, true) => read_password(input)?,
                (Some(p), false) => p.clone(),
                (None, false) => String::new(),
            };
            probe.wifi_set(ssid, &password)?;
            writeln!(
                out,
                "{}",
                trf!(
                    "Saved; the probe restarts and joins the hotspot {ssid}",
                    "已保存，探针重启后连接热点 {ssid}"
                )
            )?;
        }
        WifiCmd::Clear { .. } => {
            probe.wifi_clear()?;
            writeln!(
                out,
                "{}",
                tr(
                    "Cleared; the probe restarts and no longer joins Wi-Fi",
                    "已清除，探针重启后不再连 Wi-Fi"
                )
            )?;
        }
    }
    Ok(())
}

/// 停住、继续或复位已连上的目标内核，打印之后的状态。
pub fn cmd_core(probe: &mut Probe, op: CoreOp, out: &mut dyn Write) -> CliResult {
    let s = match op {
        CoreOp::Halt => cortex::halt(probe)?,
        CoreOp::Run => cortex::resume(probe)?,
        CoreOp::Reset { halt: true } => cortex::reset(probe, AfterReset::Halt)?,
        CoreOp::Reset { halt: false } => cortex::reset(probe, AfterReset::Run)?,
    };
    writeln!(
        out,
        "{}",
        trf!(
            "Core: {} (DHCSR 0x{:08X})",
            "内核：{}（DHCSR 0x{:08X}）",
            s.state.text(),
            s.dhcsr
        )
    )?;
    Ok(())
}

/// 从输入读一行作为密码：去掉行尾的换行，其余原样保留（密码里可以有空格）。
fn read_password(input: &mut dyn BufRead) -> CliResult<String> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    let end = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(end);
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_from_stdin_keeps_spaces() {
        let read = |s: &str| read_password(&mut s.as_bytes()).unwrap();
        assert_eq!(read("12345678\n"), "12345678");
        assert_eq!(read(" pass word \r\n"), " pass word ");
        assert_eq!(read("no-newline"), "no-newline");
        assert_eq!(read(""), "");
    }
}
