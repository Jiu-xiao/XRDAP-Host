//! XR-DAP 探针的上位机库 / Host library for XR-DAP probes.
//!
//! 打开探针、连接 SWD 目标、按变量名读写内存、让探针按固定周期采样、配置探针的 Wi-Fi。
//! USB、串口、TCP 三种连接用法相同。
//!
//! Open a probe, connect to the SWD target, read and write memory by variable name, let
//! the probe sample variables at a fixed period, and configure the probe's Wi-Fi. USB,
//! serial and TCP links behave the same.
//!
//! ```no_run
//! use xrdap::expr::Resolver;
//! use xrdap::addr::Spec;
//! use xrdap::open::{open, OpenOptions};
//!
//! # fn main() -> xrdap::Result<()> {
//! // 自动选唯一的探针；也可以写 Spec::parse("COM3")、Spec::parse("192.0.2.10")、Spec::parse("DDEEFF")
//! // Auto-select the only probe; Spec::parse("COM3"), ("192.0.2.10") or ("DDEEFF") also work
//! let mut probe = open(&Spec::Auto, &OpenOptions::default())?;
//! probe.connect(4_000_000)?;
//!
//! let mut syms = xrdap::elf::load(std::path::Path::new("app.elf"))?;
//! let speed = Resolver::new(&mut syms).resolve("motor.speed")?;
//! println!("{} = {}", speed.name, speed.read_text(&mut probe)?);
//! # Ok(())
//! # }
//! ```
//!
//! | 模块 / Module | 内容 / Content |
//! |---|---|
//! | [`open`] | 按一个字符串打开探针，或自动选择 / Open a probe from one string, or auto-select |
//! | [`discover`] | 找 USB、串口、局域网（mDNS）上的探针 / Find probes on USB, serial ports, LAN (mDNS) |
//! | [`dap`] | CMSIS-DAP 命令、SWD/ADIv5 初始化、厂商命令 / CMSIS-DAP commands, SWD/ADIv5 setup, vendor commands |
//! | [`expr`]、[`types`]、[`elf`] | 变量表达式、类型、DWARF / Variable expressions, types, DWARF |
//! | [`watch`]、[`csv`] | 探针端采样、CSV 记录 / Probe-side sampling, CSV records |
//! | [`cortex`] | 内核状态和停住、继续、复位 / Core state, halt, resume, reset |
//! | [`share`] | 把探针共享成 USB/IP 设备或 OpenOCD TCP 后端 / Share a probe over USB/IP or as an OpenOCD TCP backend |
//! | [`uart`] | Wi-Fi 无线串口 Raw TCP 3242 客户端 / Wi-Fi wireless UART raw TCP 3242 client |
//! | [`lang`] | 输出语言（中文或英文） / Output language (Chinese or English) |
//! | [`raw`] | 协议层：厂商命令、控制口编码、串口/TCP 帧、三种传输 / Protocol layer: vendor/control encoding, serial/TCP framing, transports |
//!
//! 字节格式见协议文档：<https://github.com/Jiu-xiao/XRDAP-Core/blob/main/docs/protocol.md>。
//! 完整示例在 `examples/`。
//!
//! Byte formats: the protocol document at
//! <https://github.com/Jiu-xiao/XRDAP-Core/blob/main/docs/protocol.md>.
//! Full examples: `examples/`.

pub mod addr;
mod bytes;
pub mod cortex;
pub mod csv;
pub mod dap;
pub mod discover;
#[cfg(feature = "elf")]
pub mod elf;
mod error;
pub mod expr;
pub mod flash;
pub mod lang;
pub mod open;
pub mod raw;
pub mod share;
pub mod types;
pub mod uart;
pub mod watch;

pub use error::{Error, Result};
pub use raw::control::{
    DiagInfo, RadioPairState, RadioPeerSlot, RadioPeerSummary, RadioRole, RadioRoleSetting,
    RadioSettings, UartConfig, UartConfigReply, UartParity, UartStopBits,
};
pub use raw::vendor::wifi::WifiStatus;
pub use raw::vendor::{item_status_text, Item, ItemResult};
