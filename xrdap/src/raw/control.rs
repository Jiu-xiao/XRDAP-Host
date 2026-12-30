//! 探针控制口协议（协议文档 3.7.1、8.3 节，`XRDAP-Core/xrdap/control/control.hpp`）：
//! - `0x40` (`kOpDiag`)：通用探针诊断快照（堆、运行时间、射频、无线串口统计）
//! - `0x41` (`kOpUartConfig`)：UART 线缆参数查询与设置（波特率、数据位、校验、停止位、控制线）
//! - `0x30` (`Radio::Op::kForward`)：经无线链路转发控制请求到远端探针
//!
//! Probe control port protocol (protocol document sections 3.7.1 & 8.3,
//! `XRDAP-Core/xrdap/control/control.hpp`):
//! - `0x40` (`kOpDiag`): generic probe diagnostic snapshot (heap, uptime, radio, UART counters)
//! - `0x41` (`kOpUartConfig`): UART line coding query/set (baud, data bits, parity, stop bits, line state)
//! - `0x30` (`Radio::Op::kForward`): forward a control request over the radio link to the paired peer

use std::fmt;

use crate::bytes::le_u32;
use crate::lang::tr;
use crate::raw::vendor::hex;
use crate::{trf, Error, Result};

/// 控制口操作码：读取 RadioLink 设置（`Radio::Op::kSettings`）。
pub const OP_RADIO_SETTINGS: u8 = 0x13;
/// Persist the radio routing role (AUTO, LOCAL, HOST or REMOTE).
pub const OP_RADIO_SET_ROLE: u8 = 0x14;
/// 控制口操作码：忘掉当前槽位配对（`Radio::Op::kUnpair`）。
pub const OP_RADIO_UNPAIR: u8 = 0x16;
/// 控制口操作码：开始配对（`Radio::Op::kPair`，多槽探针可附带目标槽位）。
pub const OP_RADIO_PAIR: u8 = 0x20;
/// 控制口操作码：查询多槽配对摘要或单槽详情（`Radio::Op::kPeers`）。
pub const OP_RADIO_PEERS: u8 = 0x21;
/// 控制口操作码：切换当前活动配对槽位（`Radio::Op::kSelectSlot`）。
pub const OP_RADIO_SELECT_SLOT: u8 = 0x22;
/// 控制口操作码：设置或清空配对槽位别名（`Radio::Op::kSetAlias`）。
pub const OP_RADIO_SET_ALIAS: u8 = 0x23;
/// 控制口操作码：清除指定配对槽位或全部槽位（`Radio::Op::kClearSlot`）。
pub const OP_RADIO_CLEAR_SLOT: u8 = 0x24;
/// 控制口操作码：对所有已配对槽位执行无破坏性在线与 RSSI 扫描（`Radio::Op::kScanPeers`）。
pub const OP_RADIO_SCAN_PEERS: u8 = 0x25;
/// Lite multi-slot extension. Mode 0 paired, 1 all, 2 bounded.
pub const OP_RADIO_CYCLE: u8 = 0x26;

/// 控制口操作码：经无线链路转发一个控制请求到远端探针（`Radio::Op::kForward`）。
///
/// Control port op: forward a control request over the radio link to the peer (`Radio::Op::kForward`).
pub const OP_RADIO_FORWARD: u8 = 0x30;

/// 控制口操作码：通用探针诊断统计查询（`Control::kOpDiag`）。
///
/// Control port op: generic probe diagnostics query (`Control::kOpDiag`).
pub const OP_DIAG: u8 = 0x40;

/// 控制口操作码：UART 参数查询与设置（`Control::kOpUartConfig`）。
///
/// Control port op: UART line coding query/set (`Control::kOpUartConfig`).
pub const OP_UART_CONFIG: u8 = 0x41;

/// 控制口应答状态：成功。
///
/// Control port answer status: success.
pub const STATUS_OK: u8 = 0x00;

/// 控制口应答状态：请求格式不对。
///
/// Control port answer status: malformed request.
pub const STATUS_BAD_REQUEST: u8 = 0xF1;

/// 控制口应答状态：探针不支持该操作。
///
/// Control port answer status: operation not supported by this probe.
pub const STATUS_UNSUPPORTED: u8 = 0xF2;

/// 无线转发操作的状态码（协议文档 8.3 节，`Radio::Status`）。
///
/// Status codes of radio control operations (protocol section 8.3, `Radio::Status`).
pub const RADIO_STATUS_TIMEOUT: u8 = 1;
/// 无线操作失败（Flash 或硬件错误）。
///
/// Radio operation error (flash or hardware error).
pub const RADIO_STATUS_ERROR: u8 = 2;
/// 无线操作参数错误。
///
/// Radio operation bad request.
pub const RADIO_STATUS_BAD_REQUEST: u8 = 3;
/// 探针未配对或无线未启动。
///
/// Probe is not paired or radio is not running.
pub const RADIO_STATUS_NOT_PAIRED: u8 = 4;
/// 探针正在配对。
///
/// Pairing is in progress.
pub const RADIO_STATUS_BUSY: u8 = 5;

// ------------------------------------------------------------------ kOpDiag (0x40)

/// `kOpDiag` 应答版本号。
///
/// Version byte of the `kOpDiag` answer.
pub const DIAG_VERSION: u8 = 1;

/// `kOpDiag` 成功应答固定长度（字节）。
///
/// Fixed byte length of a successful `kOpDiag` answer.
pub const DIAG_RESPONSE_SIZE: usize = 48;

/// `DiagInfo::flags` bit 0：射频正在运行。
///
/// `DiagInfo::flags` bit 0: radio link is running.
pub const DIAG_FLAG_RADIO_RUNNING: u8 = 0x01;
/// `DiagInfo::flags` bit 1：UART 处于无线远端模式。
///
/// `DiagInfo::flags` bit 1: UART is bridged to the remote peer.
pub const DIAG_FLAG_UART_REMOTE: u8 = 0x02;
/// `DiagInfo::flags` bit 2：Wi-Fi 已连接。
///
/// `DiagInfo::flags` bit 2: Wi-Fi is connected.
pub const DIAG_FLAG_WIFI_CONNECTED: u8 = 0x04;
/// `DiagInfo::flags` bit 3：正在采样。
///
/// `DiagInfo::flags` bit 3: sampling is active.
pub const DIAG_FLAG_SAMPLING: u8 = 0x08;

/// `kOpDiag (0x40)` 通用探针诊断快照（小端 48 字节应答）。
///
/// Generic probe diagnostic snapshot from `kOpDiag (0x40)` (48-byte little-endian answer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DiagInfo {
    /// 状态标志位（`DIAG_FLAG_*`）。
    ///
    /// Status flag bits (`DIAG_FLAG_*`).
    pub flags: u8,
    /// 当前空闲堆字节数。
    ///
    /// Current free heap in bytes.
    pub free_heap: u32,
    /// 启动以来的最低空闲堆字节数。
    ///
    /// Minimum free heap since boot in bytes.
    pub min_free_heap: u32,
    /// 启动以来的运行时间，毫秒。
    ///
    /// Uptime since boot, in milliseconds.
    pub uptime_ms: u32,
    /// 射频发出的包数。
    ///
    /// Radio packets transmitted.
    pub radio_tx: u32,
    /// 射频收到的好包数。
    ///
    /// Good radio packets received.
    pub radio_rx: u32,
    /// 射频错误数（CRC 错/超时等）。
    ///
    /// Radio errors (CRC errors, timeouts, etc.).
    pub radio_err: u32,
    /// UART 发送字节数。
    ///
    /// UART bytes transmitted.
    pub uart_tx_bytes: u32,
    /// UART 接收字节数。
    ///
    /// UART bytes received.
    pub uart_rx_bytes: u32,
    /// UART 发送丢弃字节数。
    ///
    /// UART TX dropped bytes.
    pub uart_tx_drop: u32,
    /// UART 接收丢弃字节数。
    ///
    /// UART RX dropped bytes.
    pub uart_rx_drop: u32,
    /// 无线 UART 重传次数。
    ///
    /// Wireless UART retry count.
    pub uart_retries: u32,
}

impl DiagInfo {
    /// 射频是否正在运行。
    pub fn radio_running(&self) -> bool {
        self.flags & DIAG_FLAG_RADIO_RUNNING != 0
    }

    /// UART 是否处于无线远端桥接模式。
    pub fn uart_remote(&self) -> bool {
        self.flags & DIAG_FLAG_UART_REMOTE != 0
    }

    /// Wi-Fi 是否已连接。
    pub fn wifi_connected(&self) -> bool {
        self.flags & DIAG_FLAG_WIFI_CONNECTED != 0
    }

    /// 是否正在采样。
    pub fn sampling(&self) -> bool {
        self.flags & DIAG_FLAG_SAMPLING != 0
    }

    /// 已置位标志的可读名称列表。
    ///
    /// Human-readable names of the flag bits that are set.
    pub fn flag_names(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        if self.radio_running() {
            names.push(tr("radio", "射频"));
        }
        if self.uart_remote() {
            names.push(tr("uart-remote", "远端串口"));
        }
        if self.wifi_connected() {
            names.push(tr("wifi", "Wi-Fi"));
        }
        if self.sampling() {
            names.push(tr("sampling", "采样中"));
        }
        names
    }
}

/// 构造 `kOpDiag (0x40)` 请求（1 字节）。
///
/// Build a `kOpDiag (0x40)` request (1 byte).
pub fn diag_request() -> Vec<u8> {
    vec![OP_DIAG]
}

/// 编码 `kOpDiag (0x40)` 成功应答（48 字节，用于测试和模拟器）。
///
/// Encode a successful `kOpDiag (0x40)` answer (48 bytes, for tests and simulators).
pub fn encode_diag_response(info: &DiagInfo) -> [u8; DIAG_RESPONSE_SIZE] {
    let mut out = [0u8; DIAG_RESPONSE_SIZE];
    out[0] = OP_DIAG;
    out[1] = STATUS_OK;
    out[2] = DIAG_VERSION;
    out[3] = info.flags;
    out[4..8].copy_from_slice(&info.free_heap.to_le_bytes());
    out[8..12].copy_from_slice(&info.min_free_heap.to_le_bytes());
    out[12..16].copy_from_slice(&info.uptime_ms.to_le_bytes());
    out[16..20].copy_from_slice(&info.radio_tx.to_le_bytes());
    out[20..24].copy_from_slice(&info.radio_rx.to_le_bytes());
    out[24..28].copy_from_slice(&info.radio_err.to_le_bytes());
    out[28..32].copy_from_slice(&info.uart_tx_bytes.to_le_bytes());
    out[32..36].copy_from_slice(&info.uart_rx_bytes.to_le_bytes());
    out[36..40].copy_from_slice(&info.uart_tx_drop.to_le_bytes());
    out[40..44].copy_from_slice(&info.uart_rx_drop.to_le_bytes());
    out[44..48].copy_from_slice(&info.uart_retries.to_le_bytes());
    out
}

/// 解码 `kOpDiag (0x40)` 应答。
///
/// Decode a `kOpDiag (0x40)` answer.
pub fn parse_diag(resp: &[u8]) -> Result<DiagInfo> {
    if resp.len() < 2 || resp[0] != OP_DIAG {
        return Err(Error::protocol(trf!(
            "Diagnostic response (0x40) is malformed: {}",
            "诊断应答（0x40）格式不对：{}",
            hex(resp)
        )));
    }
    let status = resp[1];
    if status != STATUS_OK {
        return Err(Error::Status {
            cmd: OP_DIAG,
            status,
            text: control_status_text(status),
        });
    }
    if resp.len() < DIAG_RESPONSE_SIZE {
        return Err(Error::protocol(trf!(
            "Diagnostic response (0x40) is too short ({} bytes, expected {DIAG_RESPONSE_SIZE}): {}",
            "诊断应答（0x40）太短（{} 字节，需要 {DIAG_RESPONSE_SIZE}）：{}",
            resp.len(),
            hex(resp)
        )));
    }
    let version = resp[2];
    if version != DIAG_VERSION {
        return Err(Error::protocol(trf!(
            "Unsupported diagnostic response version {version} (expected {DIAG_VERSION})",
            "不支持的诊断应答版本 {version}（需要版本 {DIAG_VERSION}）"
        )));
    }
    Ok(DiagInfo {
        flags: resp[3],
        free_heap: le_u32(resp, 4),
        min_free_heap: le_u32(resp, 8),
        uptime_ms: le_u32(resp, 12),
        radio_tx: le_u32(resp, 16),
        radio_rx: le_u32(resp, 20),
        radio_err: le_u32(resp, 24),
        uart_tx_bytes: le_u32(resp, 28),
        uart_rx_bytes: le_u32(resp, 32),
        uart_tx_drop: le_u32(resp, 36),
        uart_rx_drop: le_u32(resp, 40),
        uart_retries: le_u32(resp, 44),
    })
}

// ------------------------------------------------------------------ kOpUartConfig (0x41)

/// UART 波特率下限（与 `control.hpp` `IsValidUartConfig` 一致）。
pub const UART_MIN_BAUD: u32 = 300;
/// UART 波特率上限（与 `control.hpp` `IsValidUartConfig` 一致）。
pub const UART_MAX_BAUD: u32 = 10_000_000;

/// UART 控制线状态 bit 0：DTR。
pub const UART_LINE_DTR: u8 = 0x01;
/// UART 控制线状态 bit 1：RTS。
pub const UART_LINE_RTS: u8 = 0x02;
/// UART 控制线有效掩码（与 `control.hpp` `kUartLineMask` 一致）。
pub const UART_LINE_MASK: u8 = UART_LINE_DTR | UART_LINE_RTS;

/// `kOpUartConfig` 应答标志 bit 0：UART 正在活动。
pub const UART_FLAG_ACTIVE: u8 = 0x01;
/// `kOpUartConfig` 应答标志 bit 1：UART 桥接到无线远端。
pub const UART_FLAG_REMOTE: u8 = 0x02;
/// `kOpUartConfig` 应答标志 bit 2：配置同步到远端尚未完成。
pub const UART_FLAG_SYNC_PENDING: u8 = 0x04;

/// `kOpUartConfig` 设置请求长度（字节）。
pub const UART_CONFIG_SET_REQUEST_SIZE: usize = 9;
/// `kOpUartConfig` 成功应答长度（字节）。
pub const UART_CONFIG_RESPONSE_SIZE: usize = 11;

/// UART 校验位（编码与 USB CDC ACM `bParityType` 和 `control.hpp` 一致）。
///
/// UART parity (encoding matches USB CDC ACM `bParityType` and `control.hpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum UartParity {
    /// 无校验（0）。
    #[default]
    None = 0,
    /// 奇校验（1）。
    Odd = 1,
    /// 偶校验（2）。
    Even = 2,
    /// 标记校验（3）。
    Mark = 3,
    /// 空格校验（4）。
    Space = 4,
}

impl UartParity {
    /// 从协议字节解码。
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::None),
            1 => Some(Self::Odd),
            2 => Some(Self::Even),
            3 => Some(Self::Mark),
            4 => Some(Self::Space),
            _ => None,
        }
    }

    /// 协议编码字节。
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    /// 短标记（`N`/`O`/`E`/`M`/`S`）。
    pub fn short_char(self) -> char {
        match self {
            Self::None => 'N',
            Self::Odd => 'O',
            Self::Even => 'E',
            Self::Mark => 'M',
            Self::Space => 'S',
        }
    }

    /// 解析命令行字符串：`none`/`n`、`odd`/`o`、`even`/`e`、`mark`/`m`、`space`/`s`。
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "none" | "n" => Ok(Self::None),
            "odd" | "o" => Ok(Self::Odd),
            "even" | "e" => Ok(Self::Even),
            "mark" | "m" => Ok(Self::Mark),
            "space" | "s" => Ok(Self::Space),
            _ => Err(Error::usage(trf!(
                "Invalid parity {s:?} (expected none, odd, even, mark, or space)",
                "校验位 {s:?} 不合法（应为 none、odd、even、mark 或 space）"
            ))),
        }
    }
}

impl fmt::Display for UartParity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Odd => "odd",
            Self::Even => "even",
            Self::Mark => "mark",
            Self::Space => "space",
        })
    }
}

/// UART 停止位（编码与 USB CDC ACM `bCharFormat` 和 `control.hpp` 一致）。
///
/// UART stop bits (encoding matches USB CDC ACM `bCharFormat` and `control.hpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum UartStopBits {
    /// 1 位停止位（0）。
    #[default]
    One = 0,
    /// 1.5 位停止位（1）。
    OnePointFive = 1,
    /// 2 位停止位（2）。
    Two = 2,
}

impl UartStopBits {
    /// 从协议字节解码。
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::One),
            1 => Some(Self::OnePointFive),
            2 => Some(Self::Two),
            _ => None,
        }
    }

    /// 协议编码字节。
    pub fn to_u8(self) -> u8 {
        self as u8
    }

    /// 短文字（`1`/`1.5`/`2`）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::One => "1",
            Self::OnePointFive => "1.5",
            Self::Two => "2",
        }
    }

    /// 解析命令行字符串：`1`、`1.5`、`2`。
    pub fn parse(s: &str) -> Result<Self> {
        match s.trim() {
            "1" => Ok(Self::One),
            "1.5" => Ok(Self::OnePointFive),
            "2" => Ok(Self::Two),
            _ => Err(Error::usage(trf!(
                "Invalid stop bits {s:?} (expected 1, 1.5, or 2)",
                "停止位 {s:?} 不合法（应为 1、1.5 或 2）"
            ))),
        }
    }
}

impl fmt::Display for UartStopBits {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// UART 线缆参数（与 `control.hpp` `XrDap::Control::UartConfig` 对齐）。
///
/// UART line parameters (matches `XrDap::Control::UartConfig` in `control.hpp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UartConfig {
    /// 波特率（300 到 10_000_000）。
    pub baud: u32,
    /// 数据位（5 到 8）。
    pub data_bits: u8,
    /// 校验位。
    pub parity: UartParity,
    /// 停止位。
    pub stop_bits: UartStopBits,
    /// 控制线状态（`UART_LINE_DTR` / `UART_LINE_RTS`）。
    pub line_state: u8,
}

impl Default for UartConfig {
    fn default() -> Self {
        Self {
            baud: 115_200,
            data_bits: 8,
            parity: UartParity::None,
            stop_bits: UartStopBits::One,
            line_state: 0,
        }
    }
}

impl UartConfig {
    /// 按 `control.hpp` 的 `IsValidUartConfig` 校验参数范围。
    ///
    /// Validate parameters against `IsValidUartConfig` in `control.hpp`.
    pub fn validate(&self) -> Result<()> {
        if !(UART_MIN_BAUD..=UART_MAX_BAUD).contains(&self.baud) {
            return Err(Error::usage(trf!(
                "UART baud rate {} is out of range ({UART_MIN_BAUD} to {UART_MAX_BAUD})",
                "UART 波特率 {} 超出范围（{UART_MIN_BAUD} 到 {UART_MAX_BAUD}）",
                self.baud
            )));
        }
        if !(5..=8).contains(&self.data_bits) {
            return Err(Error::usage(trf!(
                "UART data bits {} is invalid (expected 5, 6, 7, or 8)",
                "UART 数据位 {} 不合法（应为 5、6、7 或 8）",
                self.data_bits
            )));
        }
        if self.line_state & !UART_LINE_MASK != 0 {
            return Err(Error::usage(trf!(
                "UART line state 0x{:02X} contains unsupported bits (mask 0x{:02X})",
                "UART 控制线状态 0x{:02X} 包含不支持的位（掩码 0x{:02X}）",
                self.line_state,
                UART_LINE_MASK
            )));
        }
        Ok(())
    }

    /// 简短的帧格式描述，例如 `115200 8N1`。
    ///
    /// Short framing summary, e.g. `115200 8N1`.
    pub fn summary(&self) -> String {
        format!(
            "{} {}{}{}",
            self.baud,
            self.data_bits,
            self.parity.short_char(),
            self.stop_bits.as_str()
        )
    }
}

/// `kOpUartConfig (0x41)` 应答内容：当前生效的参数与状态标志。
///
/// `kOpUartConfig (0x41)` answer: active line coding and status flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UartConfigReply {
    /// 当前 UART 参数。
    pub config: UartConfig,
    /// 状态标志（`UART_FLAG_*`）。
    pub flags: u8,
}

impl UartConfigReply {
    /// UART 是否正在活动。
    pub fn active(&self) -> bool {
        self.flags & UART_FLAG_ACTIVE != 0
    }

    /// UART 是否桥接到无线远端。
    pub fn remote(&self) -> bool {
        self.flags & UART_FLAG_REMOTE != 0
    }

    /// 配置是否仍在等待同步到远端。
    pub fn sync_pending(&self) -> bool {
        self.flags & UART_FLAG_SYNC_PENDING != 0
    }
}

/// 构造 `kOpUartConfig (0x41)` 查询请求（1 字节）。
///
/// Build a `kOpUartConfig (0x41)` query request (1 byte).
pub fn uart_config_query_request() -> Vec<u8> {
    vec![OP_UART_CONFIG]
}

/// 构造 `kOpUartConfig (0x41)` 设置请求（9 字节）。
///
/// Build a `kOpUartConfig (0x41)` set request (9 bytes).
pub fn uart_config_set_request(cfg: &UartConfig) -> Result<Vec<u8>> {
    cfg.validate()?;
    let mut out = Vec::with_capacity(UART_CONFIG_SET_REQUEST_SIZE);
    out.push(OP_UART_CONFIG);
    out.push(cfg.data_bits);
    out.push(cfg.parity.to_u8());
    out.push(cfg.stop_bits.to_u8());
    out.extend_from_slice(&cfg.baud.to_le_bytes());
    out.push(cfg.line_state);
    Ok(out)
}

/// 编码 `kOpUartConfig (0x41)` 成功应答（11 字节，用于测试和模拟器）。
///
/// Encode a successful `kOpUartConfig (0x41)` answer (11 bytes, for tests and simulators).
pub fn encode_uart_config_response(cfg: &UartConfig, flags: u8) -> [u8; UART_CONFIG_RESPONSE_SIZE] {
    let mut out = [0u8; UART_CONFIG_RESPONSE_SIZE];
    out[0] = OP_UART_CONFIG;
    out[1] = STATUS_OK;
    out[2] = cfg.data_bits;
    out[3] = cfg.parity.to_u8();
    out[4] = cfg.stop_bits.to_u8();
    out[5..9].copy_from_slice(&cfg.baud.to_le_bytes());
    out[9] = cfg.line_state;
    out[10] = flags;
    out
}

/// 解码 `kOpUartConfig (0x41)` 应答。
///
/// Decode a `kOpUartConfig (0x41)` answer.
pub fn parse_uart_config(resp: &[u8]) -> Result<UartConfigReply> {
    if resp.len() < 2 || resp[0] != OP_UART_CONFIG {
        return Err(Error::protocol(trf!(
            "UART config response (0x41) is malformed: {}",
            "UART 配置应答（0x41）格式不对：{}",
            hex(resp)
        )));
    }
    let status = resp[1];
    if status != STATUS_OK {
        return Err(Error::Status {
            cmd: OP_UART_CONFIG,
            status,
            text: control_status_text(status),
        });
    }
    if resp.len() < UART_CONFIG_RESPONSE_SIZE {
        return Err(Error::protocol(trf!(
            "UART config response (0x41) is too short ({} bytes, expected {UART_CONFIG_RESPONSE_SIZE}): {}",
            "UART 配置应答（0x41）太短（{} 字节，需要 {UART_CONFIG_RESPONSE_SIZE}）：{}",
            resp.len(),
            hex(resp)
        )));
    }
    let data_bits = resp[2];
    let parity = UartParity::from_u8(resp[3]).ok_or_else(|| {
        Error::protocol(trf!(
            "UART config response has unknown parity value {}",
            "UART 配置应答里的校验位编码无效：{}",
            resp[3]
        ))
    })?;
    let stop_bits = UartStopBits::from_u8(resp[4]).ok_or_else(|| {
        Error::protocol(trf!(
            "UART config response has unknown stop bits value {}",
            "UART 配置应答里的停止位编码无效：{}",
            resp[4]
        ))
    })?;
    let baud = le_u32(resp, 5);
    let line_state = resp[9];
    let flags = resp[10];
    let config = UartConfig {
        baud,
        data_bits,
        parity,
        stop_bits,
        line_state,
    };
    if !(UART_MIN_BAUD..=UART_MAX_BAUD).contains(&config.baud)
        || !(5..=8).contains(&config.data_bits)
        || (config.line_state & !UART_LINE_MASK) != 0
    {
        return Err(Error::protocol(trf!(
            "UART config response has out-of-range parameters: {}",
            "UART 配置应答里的参数超出范围：{}",
            hex(resp)
        )));
    }
    Ok(UartConfigReply { config, flags })
}

// ------------------------------------------------------------------ Radio::Op::kForward (0x30)

/// 构造 `Radio::Op::kForward (0x30)` 转发请求：在内部控制请求前加上 `0x30`。
/// 协议禁止空请求或嵌套转发 `0x30`。
///
/// Build a `Radio::Op::kForward (0x30)` request by prefixing `inner` with `0x30`.
/// Empty requests and nested `0x30` forwards are rejected per the protocol.
pub fn forward_request(inner: &[u8]) -> Result<Vec<u8>> {
    if inner.is_empty() {
        return Err(Error::usage(tr(
            "Forwarded control request cannot be empty",
            "转发的控制请求不能为空",
        )));
    }
    if inner[0] == OP_RADIO_FORWARD {
        return Err(Error::usage(tr(
            "Cannot nest radio forward (0x30) requests",
            "不能嵌套转发无线控制请求（0x30）",
        )));
    }
    let mut out = Vec::with_capacity(1 + inner.len());
    out.push(OP_RADIO_FORWARD);
    out.extend_from_slice(inner);
    Ok(out)
}

/// 检查 `Radio::Op::kForward (0x30)` 的应答：
/// - 若本地探针转发失败，应答以 `0x30` 开头（`[0x30, status]`），转换为 [`Error::Status`]；
/// - 若远端探针已应答，本地探针原样返回远端应答（以内部 op 开头），这里直接返回该切片。
///
/// Inspect a `Radio::Op::kForward (0x30)` answer:
/// - If forwarding failed locally, the answer starts with `0x30` (`[0x30, status]`) and becomes
///   [`Error::Status`];
/// - If the peer answered, the local probe returns the peer's answer verbatim (starting with the
///   inner op), which is returned here as-is.
pub fn check_forwarded(resp: &[u8]) -> Result<&[u8]> {
    if resp.is_empty() {
        return Err(Error::protocol(tr(
            "Radio forward (0x30) returned an empty answer",
            "无线转发（0x30）返回空应答",
        )));
    }
    if resp[0] == OP_RADIO_FORWARD {
        if resp.len() < 2 {
            return Err(Error::protocol(trf!(
                "Radio forward (0x30) response is malformed: {}",
                "无线转发（0x30）应答格式不对：{}",
                hex(resp)
            )));
        }
        return Err(Error::Status {
            cmd: OP_RADIO_FORWARD,
            status: resp[1],
            text: radio_status_text(resp[1]),
        });
    }
    Ok(resp)
}

// ------------------------------------------------------------------ Radio 1-to-N (0x13..0x25)

/// 1 对多最大配对槽位数（仅 RMLINK-S3 支持）。
pub const RADIO_MAX_SLOTS: u8 = 8;
/// 对端别名上限（字节，UTF-8）。
pub const RADIO_ALIAS_MAX: usize = 16;
/// 未测或未知的 RSSI 编码哨兵值。
pub const RADIO_RSSI_UNKNOWN: i8 = -128;

/// `kSettings (0x13)` 应答长度。
pub const RADIO_SETTINGS_RESPONSE_SIZE: usize = 24;
/// `kPeers (0x21)` 摘要 / `kScanPeers (0x25)` 应答长度。
pub const RADIO_PEER_SUMMARY_SIZE: usize = 14;
/// `kPeers <slot> (0x21)` 单槽详情应答长度。
pub const RADIO_PEER_SLOT_SIZE: usize = 39;

/// 探针持久保存的角色模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RadioRoleSetting {
    #[default]
    Auto = 0,
    Local = 1,
    Host = 2,
    Remote = 3,
}

impl RadioRoleSetting {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Auto),
            1 => Some(Self::Local),
            2 => Some(Self::Host),
            3 => Some(Self::Remote),
            _ => None,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Local => "LOCAL",
            Self::Host => "HOST",
            Self::Remote => "REMOTE",
        }
    }
}

/// 探针当前实际运行的无线角色。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RadioRole {
    #[default]
    Local = 0,
    Host = 1,
    Remote = 2,
}

impl RadioRole {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Local),
            1 => Some(Self::Host),
            2 => Some(Self::Remote),
            _ => None,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Local => tr("local", "本地"),
            Self::Host => tr("host", "主机"),
            Self::Remote => tr("remote", "远端"),
        }
    }
}

/// 无线配对状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum RadioPairState {
    #[default]
    Idle = 0,
    Running = 1,
    Done = 2,
    Failed = 3,
}

impl RadioPairState {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Idle),
            1 => Some(Self::Running),
            2 => Some(Self::Done),
            3 => Some(Self::Failed),
            _ => None,
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::Idle => tr("idle", "空闲"),
            Self::Running => tr("pairing", "配对中"),
            Self::Done => tr("paired", "已完成"),
            Self::Failed => tr("failed", "失败"),
        }
    }
}

/// `0x13` 无线设置与状态快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioSettings {
    pub role_setting: RadioRoleSetting,
    pub rate: u8,
    pub paired: bool,
    pub safe_mode: bool,
    pub role: RadioRole,
    pub pair_state: RadioPairState,
    pub link_id: u32,
    pub peer_uid: [u8; 12],
}

/// `0x21` / `0x25` 8 槽摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioPeerSummary {
    pub slot_count: u8,
    pub active_slot: u8,
    pub valid_mask: u8,
    pub online_mask: u8,
    pub rssi: [Option<i8>; 8],
}

/// `0x21 <slot>` 单个槽位详情。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RadioPeerSlot {
    pub slot: u8,
    pub valid: bool,
    pub active: bool,
    pub online: bool,
    pub rssi: Option<i8>,
    pub link_id: u32,
    pub peer_uid: [u8; 12],
    pub alias: String,
}

impl RadioPeerSlot {
    /// Ignore only transient presence, RSSI and selection changes.
    pub fn same_binding(&self, other: &Self) -> bool {
        self.slot == other.slot
            && self.valid == other.valid
            && self.link_id == other.link_id
            && self.peer_uid == other.peer_uid
            && self.alias == other.alias
    }

    /// 前 6 字节 MAC（12 位大写十六进制），与探针序列号前缀一致。
    pub fn short_uid(&self) -> String {
        if !self.valid {
            return "-".into();
        }
        format!(
            "{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}",
            self.peer_uid[0],
            self.peer_uid[1],
            self.peer_uid[2],
            self.peer_uid[3],
            self.peer_uid[4],
            self.peer_uid[5]
        )
    }

    /// 优先返回别名；未设置别名时回退到 MAC 短号。
    pub fn display_name(&self) -> String {
        if !self.alias.is_empty() {
            self.alias.clone()
        } else {
            self.short_uid()
        }
    }
}

fn check_radio_reply(op: u8, resp: &[u8]) -> Result<()> {
    if resp.len() < 2 || resp[0] != op {
        return Err(Error::protocol(trf!(
            "Radio control response (0x{op:02X}) is malformed: {}",
            "无线控制应答（0x{op:02X}）格式不对：{}",
            hex(resp)
        )));
    }
    if resp[1] != STATUS_OK {
        return Err(Error::Status {
            cmd: op,
            status: resp[1],
            text: radio_status_text(resp[1]),
        });
    }
    Ok(())
}

fn check_slot(slot: u8) -> Result<()> {
    if slot >= RADIO_MAX_SLOTS {
        return Err(Error::usage(trf!(
            "Peer slot {slot} is out of range (expected 0..{})",
            "配对槽位 {slot} 超出范围（应为 0..{}）",
            RADIO_MAX_SLOTS - 1
        )));
    }
    Ok(())
}

pub fn radio_settings_request() -> Vec<u8> {
    vec![OP_RADIO_SETTINGS]
}

pub fn radio_peers_summary_request() -> Vec<u8> {
    vec![OP_RADIO_PEERS]
}

pub fn radio_peer_slot_request(slot: u8) -> Result<Vec<u8>> {
    check_slot(slot)?;
    Ok(vec![OP_RADIO_PEERS, slot])
}

pub fn radio_select_slot_request(slot: u8) -> Result<Vec<u8>> {
    check_slot(slot)?;
    Ok(vec![OP_RADIO_SELECT_SLOT, slot])
}

pub fn radio_set_alias_request(slot: u8, alias: &str) -> Result<Vec<u8>> {
    check_slot(slot)?;
    let bytes = alias.as_bytes();
    if bytes.len() > RADIO_ALIAS_MAX {
        return Err(Error::usage(trf!(
            "Alias is too long ({} bytes, max {RADIO_ALIAS_MAX})",
            "别名太长（{} 字节，最多 {RADIO_ALIAS_MAX}）",
            bytes.len()
        )));
    }
    if bytes.contains(&0) {
        return Err(Error::usage(tr(
            "Alias cannot contain NUL bytes",
            "别名不能包含 NUL 字节",
        )));
    }
    let mut req = Vec::with_capacity(2 + bytes.len());
    req.push(OP_RADIO_SET_ALIAS);
    req.push(slot);
    req.extend_from_slice(bytes);
    Ok(req)
}

pub fn radio_clear_slot_request(slot: Option<u8>) -> Vec<u8> {
    match slot {
        Some(s) => vec![OP_RADIO_CLEAR_SLOT, s],
        None => vec![OP_RADIO_CLEAR_SLOT, 0xFF],
    }
}

pub fn radio_scan_peers_request(mask: Option<u8>) -> Vec<u8> {
    match mask {
        Some(m) => vec![OP_RADIO_SCAN_PEERS, m],
        None => vec![OP_RADIO_SCAN_PEERS],
    }
}

pub fn radio_pair_request(slot: Option<u8>) -> Result<Vec<u8>> {
    match slot {
        Some(s) => {
            check_slot(s)?;
            Ok(vec![OP_RADIO_PAIR, s])
        }
        None => Ok(vec![OP_RADIO_PAIR]),
    }
}

pub fn radio_unpair_request() -> Vec<u8> {
    vec![OP_RADIO_UNPAIR]
}

pub fn parse_radio_settings(resp: &[u8]) -> Result<RadioSettings> {
    check_radio_reply(OP_RADIO_SETTINGS, resp)?;
    if resp.len() < RADIO_SETTINGS_RESPONSE_SIZE {
        return Err(Error::protocol(trf!(
            "Radio settings response (0x13) is too short ({} bytes, expected {RADIO_SETTINGS_RESPONSE_SIZE})",
            "无线设置应答（0x13）太短（{} 字节，需要 {RADIO_SETTINGS_RESPONSE_SIZE}）",
            resp.len()
        )));
    }
    let role_setting = RadioRoleSetting::from_u8(resp[2]).ok_or_else(|| {
        Error::protocol(trf!("Unknown role setting {}", "未知角色设置 {}", resp[2]))
    })?;
    let role = RadioRole::from_u8(resp[6]).ok_or_else(|| {
        Error::protocol(trf!("Unknown current role {}", "未知当前角色 {}", resp[6]))
    })?;
    let pair_state = RadioPairState::from_u8(resp[7]).ok_or_else(|| {
        Error::protocol(trf!("Unknown pair state {}", "未知配对状态 {}", resp[7]))
    })?;
    let mut peer_uid = [0u8; 12];
    peer_uid.copy_from_slice(&resp[12..24]);
    Ok(RadioSettings {
        role_setting,
        rate: resp[3],
        paired: resp[4] != 0,
        safe_mode: resp[5] != 0,
        role,
        pair_state,
        link_id: le_u32(resp, 8),
        peer_uid,
    })
}

pub fn parse_radio_peer_summary(op: u8, resp: &[u8]) -> Result<RadioPeerSummary> {
    check_radio_reply(op, resp)?;
    if resp.len() < RADIO_PEER_SUMMARY_SIZE {
        return Err(Error::protocol(trf!(
            "Radio peer summary (0x{op:02X}) is too short ({} bytes, expected {RADIO_PEER_SUMMARY_SIZE})",
            "无线槽位摘要（0x{op:02X}）太短（{} 字节，需要 {RADIO_PEER_SUMMARY_SIZE}）",
            resp.len()
        )));
    }
    let count = resp[2];
    let active = resp[3];
    let valid = resp[4];
    let online = resp[5];
    if !(1..=RADIO_MAX_SLOTS).contains(&count)
        || active >= count
        || u16::from(valid) >= (1u16 << count)
        || online & !valid != 0
    {
        return Err(Error::protocol(trf!(
            "Radio peer summary has invalid slot indices or masks: {}",
            "无线槽位摘要的槽位编号或掩码无效：{}",
            hex(resp)
        )));
    }
    let mut rssi = [None; 8];
    for (i, dst) in rssi.iter_mut().enumerate() {
        let raw = resp[6 + i] as i8;
        if raw != RADIO_RSSI_UNKNOWN {
            *dst = Some(raw);
        }
    }
    Ok(RadioPeerSummary {
        slot_count: resp[2],
        active_slot: resp[3],
        valid_mask: resp[4],
        online_mask: resp[5],
        rssi,
    })
}

pub fn parse_radio_peer_slot(resp: &[u8]) -> Result<RadioPeerSlot> {
    check_radio_reply(OP_RADIO_PEERS, resp)?;
    if resp.len() < RADIO_PEER_SLOT_SIZE {
        return Err(Error::protocol(trf!(
            "Radio peer slot (0x21) is too short ({} bytes, expected {RADIO_PEER_SLOT_SIZE})",
            "无线单槽详情（0x21）太短（{} 字节，需要 {RADIO_PEER_SLOT_SIZE}）",
            resp.len()
        )));
    }
    let raw_rssi = resp[6] as i8;
    let rssi = (raw_rssi != RADIO_RSSI_UNKNOWN).then_some(raw_rssi);
    let mut peer_uid = [0u8; 12];
    peer_uid.copy_from_slice(&resp[11..23]);
    let alias_raw = &resp[23..39];
    let alias_end = alias_raw
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(alias_raw.len());
    let alias = String::from_utf8_lossy(&alias_raw[..alias_end]).into_owned();
    Ok(RadioPeerSlot {
        slot: resp[2],
        valid: resp[3] != 0,
        active: resp[4] != 0,
        online: resp[5] != 0,
        rssi,
        link_id: le_u32(resp, 7),
        peer_uid,
        alias,
    })
}

pub fn parse_radio_select_slot(resp: &[u8]) -> Result<(u8, bool)> {
    check_radio_reply(OP_RADIO_SELECT_SLOT, resp)?;
    if resp.len() < 4 {
        return Err(Error::protocol(trf!(
            "Radio select response (0x22) is malformed: {}",
            "切槽应答（0x22）格式不对：{}",
            hex(resp)
        )));
    }
    Ok((resp[2], resp[3] != 0))
}

pub fn parse_radio_simple_ack(op: u8, resp: &[u8]) -> Result<()> {
    check_radio_reply(op, resp)
}

/// 控制口通用状态码说明。
///
/// Human-readable text for generic control port status codes.
pub fn control_status_text(status: u8) -> &'static str {
    match status {
        STATUS_OK => tr("success", "成功"),
        1 => tr("invalid argument", "参数非法"),
        2 => tr("not allowed in the current state", "当前状态不允许"),
        3 => tr("out of resources", "资源不足"),
        STATUS_BAD_REQUEST => tr("malformed control port request", "控制口请求格式不对"),
        STATUS_UNSUPPORTED => tr(
            "the probe does not support this control operation",
            "探针不支持这个控制口操作",
        ),
        _ => tr("undefined status", "未定义的状态"),
    }
}

/// 无线转发控制操作的状态码说明（协议文档 8.3 节）。
///
/// Human-readable text for radio forward status codes (protocol section 8.3).
pub fn radio_status_text(status: u8) -> &'static str {
    match status {
        STATUS_OK => tr("success", "成功"),
        RADIO_STATUS_TIMEOUT => tr(
            "remote probe did not answer (timeout)",
            "远端探针无应答（超时）",
        ),
        RADIO_STATUS_ERROR => tr("radio or storage error", "射频或存储出错"),
        RADIO_STATUS_BAD_REQUEST => tr("invalid forward request", "转发请求参数非法"),
        RADIO_STATUS_NOT_PAIRED => tr(
            "probe is not paired or radio is not running",
            "探针未配对或无线未运行",
        ),
        RADIO_STATUS_BUSY => tr(
            "radio is busy (pairing, active debug/UART session, or forced HOST mode; end session or switch role back to AUTO)",
            "无线正忙（正在配对、存在活跃调试/串口会话，或处于强制 HOST 模式；请结束会话或切回 AUTO）",
        ),
        STATUS_BAD_REQUEST => tr("malformed control port request", "控制口请求格式不对"),
        STATUS_UNSUPPORTED => tr(
            "the probe does not support radio forwarding (0x30)",
            "探针不支持无线转发（0x30）",
        ),
        _ => tr("undefined radio status", "未定义的无线状态"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diag_encode_decode_matches_control_hpp() {
        assert_eq!(diag_request(), [0x40]);
        let info = DiagInfo {
            flags: DIAG_FLAG_RADIO_RUNNING | DIAG_FLAG_UART_REMOTE | DIAG_FLAG_WIFI_CONNECTED,
            free_heap: 0x0002_3456,
            min_free_heap: 0x0001_2345,
            uptime_ms: 0x0102_0304,
            radio_tx: 100,
            radio_rx: 98,
            radio_err: 2,
            uart_tx_bytes: 4096,
            uart_rx_bytes: 8192,
            uart_tx_drop: 3,
            uart_rx_drop: 4,
            uart_retries: 5,
        };
        let raw = encode_diag_response(&info);
        assert_eq!(raw.len(), 48);
        assert_eq!(raw[0], 0x40);
        assert_eq!(raw[1], 0x00);
        assert_eq!(raw[2], 1);
        assert_eq!(raw[3], 0x07);
        assert_eq!(&raw[4..8], &[0x56, 0x34, 0x02, 0x00]);
        assert_eq!(&raw[8..12], &[0x45, 0x23, 0x01, 0x00]);
        assert_eq!(&raw[12..16], &[0x04, 0x03, 0x02, 0x01]);
        assert_eq!(&raw[44..48], &5u32.to_le_bytes());

        let parsed = parse_diag(&raw).unwrap();
        assert_eq!(parsed, info);
        assert!(parsed.radio_running());
        assert!(parsed.uart_remote());
        assert!(parsed.wifi_connected());
        assert!(!parsed.sampling());
    }

    #[test]
    fn diag_errors_and_bad_version() {
        assert!(matches!(
            parse_diag(&[0x40, STATUS_UNSUPPORTED]),
            Err(Error::Status {
                cmd: 0x40,
                status: 0xF2,
                ..
            })
        ));
        let mut wrong_ver = encode_diag_response(&DiagInfo::default());
        wrong_ver[2] = 2;
        assert!(matches!(parse_diag(&wrong_ver), Err(Error::Protocol(_))));
        assert!(matches!(
            parse_diag(&wrong_ver[..47]),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(parse_diag(&[0x41, 0x00]), Err(Error::Protocol(_))));
    }

    #[test]
    fn uart_config_encode_decode_matches_control_hpp() {
        assert_eq!(uart_config_query_request(), [0x41]);
        let cfg = UartConfig {
            baud: 921_600,
            data_bits: 8,
            parity: UartParity::Even,
            stop_bits: UartStopBits::Two,
            line_state: UART_LINE_DTR | UART_LINE_RTS,
        };
        let req = uart_config_set_request(&cfg).unwrap();
        assert_eq!(req.len(), 9);
        assert_eq!(
            req,
            [
                0x41, 8, 2, 2, 0x00, 0x10, 0x0E, 0x00, // 921600 = 0x000E1000 LE
                0x03,
            ]
        );
        let resp = encode_uart_config_response(&cfg, UART_FLAG_ACTIVE | UART_FLAG_REMOTE);
        assert_eq!(resp.len(), 11);
        assert_eq!(
            resp,
            [0x41, 0x00, 8, 2, 2, 0x00, 0x10, 0x0E, 0x00, 0x03, 0x03]
        );
        let reply = parse_uart_config(&resp).unwrap();
        assert_eq!(reply.config, cfg);
        assert_eq!(reply.flags, 0x03);
        assert!(reply.active());
        assert!(reply.remote());
        assert!(!reply.sync_pending());
        assert_eq!(cfg.summary(), "921600 8E2");
    }

    #[test]
    fn uart_config_validation_and_errors() {
        let too_slow = UartConfig {
            baud: 299,
            ..Default::default()
        };
        assert!(matches!(
            uart_config_set_request(&too_slow),
            Err(Error::Usage(_))
        ));
        let too_fast = UartConfig {
            baud: 10_000_001,
            ..Default::default()
        };
        assert!(matches!(
            uart_config_set_request(&too_fast),
            Err(Error::Usage(_))
        ));
        let bad_bits = UartConfig {
            data_bits: 9,
            ..Default::default()
        };
        assert!(matches!(
            uart_config_set_request(&bad_bits),
            Err(Error::Usage(_))
        ));
        let bad_line = UartConfig {
            line_state: 0x04,
            ..Default::default()
        };
        assert!(matches!(
            uart_config_set_request(&bad_line),
            Err(Error::Usage(_))
        ));
        assert!(matches!(
            parse_uart_config(&[0x41, STATUS_BAD_REQUEST]),
            Err(Error::Status {
                cmd: 0x41,
                status: 0xF1,
                ..
            })
        ));
        let mut bad_parity = encode_uart_config_response(&UartConfig::default(), 0);
        bad_parity[3] = 5;
        assert!(matches!(
            parse_uart_config(&bad_parity),
            Err(Error::Protocol(_))
        ));
        let mut bad_stop = encode_uart_config_response(&UartConfig::default(), 0);
        bad_stop[4] = 3;
        assert!(matches!(
            parse_uart_config(&bad_stop),
            Err(Error::Protocol(_))
        ));
        let bad_reply_baud = encode_uart_config_response(&too_slow, 0);
        assert!(matches!(
            parse_uart_config(&bad_reply_baud),
            Err(Error::Protocol(_))
        ));
        let bad_reply_bits = encode_uart_config_response(&bad_bits, 0);
        assert!(matches!(
            parse_uart_config(&bad_reply_bits),
            Err(Error::Protocol(_))
        ));
        let bad_reply_line = encode_uart_config_response(&bad_line, 0);
        assert!(matches!(
            parse_uart_config(&bad_reply_line),
            Err(Error::Protocol(_))
        ));
        assert!(matches!(
            parse_uart_config(&bad_stop[..10]),
            Err(Error::Protocol(_))
        ));
    }

    #[test]
    fn radio_forward_request_and_response() {
        assert_eq!(forward_request(&[OP_DIAG]).unwrap(), [0x30, 0x40]);
        assert!(forward_request(&[]).is_err());
        assert!(forward_request(&[0x30, 0x40]).is_err());

        // Peer answered with a DiagInfo response directly
        let diag_resp = encode_diag_response(&DiagInfo {
            free_heap: 42_000,
            ..Default::default()
        });
        let inner = check_forwarded(&diag_resp).unwrap();
        assert_eq!(parse_diag(inner).unwrap().free_heap, 42_000);

        // Local probe reports peer timeout or not paired
        assert!(matches!(
            check_forwarded(&[0x30, RADIO_STATUS_TIMEOUT]),
            Err(Error::Status {
                cmd: 0x30,
                status: 1,
                ..
            })
        ));
        assert!(matches!(
            check_forwarded(&[0x30, RADIO_STATUS_NOT_PAIRED]),
            Err(Error::Status {
                cmd: 0x30,
                status: 4,
                ..
            })
        ));
    }

    #[test]
    fn radio_settings_and_peers_encode_decode() {
        assert_eq!(radio_settings_request(), [OP_RADIO_SETTINGS]);
        assert_eq!(radio_pair_request(None).unwrap(), [OP_RADIO_PAIR]);
        assert_eq!(radio_pair_request(Some(3)).unwrap(), [OP_RADIO_PAIR, 3]);
        assert!(radio_pair_request(Some(8)).is_err());

        let mut s_raw = [0u8; RADIO_SETTINGS_RESPONSE_SIZE];
        s_raw[0] = OP_RADIO_SETTINGS;
        s_raw[1] = STATUS_OK;
        s_raw[2] = 0; // AUTO
        s_raw[3] = 0; // HIGH
        s_raw[4] = 1; // paired
        s_raw[5] = 0; // safe_mode
        s_raw[6] = 1; // HOST
        s_raw[7] = 2; // DONE
        s_raw[8..12].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        s_raw[12..24].copy_from_slice(&[0xE0, 0x72, 0xA1, 0xC0, 0x7E, 0x44, 1, 2, 3, 4, 5, 6]);
        let st = parse_radio_settings(&s_raw).unwrap();
        assert_eq!(st.role_setting, RadioRoleSetting::Auto);
        assert_eq!(st.role, RadioRole::Host);
        assert_eq!(st.pair_state, RadioPairState::Done);
        assert!(st.paired);
        assert_eq!(st.link_id, 0x1234_5678);

        let mut sum_raw = [0u8; RADIO_PEER_SUMMARY_SIZE];
        sum_raw[0] = OP_RADIO_SCAN_PEERS;
        sum_raw[1] = STATUS_OK;
        sum_raw[2] = 8;
        sum_raw[3] = 2;
        sum_raw[4] = 0b0010_0101;
        sum_raw[5] = 0b0000_0100;
        sum_raw[6..14].fill(RADIO_RSSI_UNKNOWN as u8);
        sum_raw[6 + 2] = (-43i8) as u8;
        let sum = parse_radio_peer_summary(OP_RADIO_SCAN_PEERS, &sum_raw).unwrap();
        assert_eq!(sum.slot_count, 8);
        assert_eq!(sum.active_slot, 2);
        assert_eq!(sum.rssi[2], Some(-43));
        assert_eq!(sum.rssi[0], None);
        for (index, invalid) in [(2, 9), (3, 8), (4, 1), (5, 0b0000_1000)] {
            let mut malformed = sum_raw;
            malformed[index] = invalid;
            assert!(parse_radio_peer_summary(OP_RADIO_SCAN_PEERS, &malformed).is_err());
        }

        let mut slot_raw = [0u8; RADIO_PEER_SLOT_SIZE];
        slot_raw[0] = OP_RADIO_PEERS;
        slot_raw[1] = STATUS_OK;
        slot_raw[2] = 2;
        slot_raw[3] = 1;
        slot_raw[4] = 1;
        slot_raw[5] = 1;
        slot_raw[6] = (-43i8) as u8;
        slot_raw[7..11].copy_from_slice(&0xABCD_0001u32.to_le_bytes());
        slot_raw[11..23].copy_from_slice(&[0xE0, 0x72, 0xA1, 0xC0, 0x7E, 0x44, 0, 0, 0, 0, 0, 0]);
        slot_raw[23..30].copy_from_slice(b"stm32g4");
        let slot = parse_radio_peer_slot(&slot_raw).unwrap();
        assert!(slot.valid && slot.active && slot.online);
        assert_eq!(slot.rssi, Some(-43));
        assert_eq!(slot.alias, "stm32g4");
        assert_eq!(slot.short_uid(), "E072A1C07E44");
        assert_eq!(slot.display_name(), "stm32g4");

        let alias_req = radio_set_alias_request(2, "motor-a").unwrap();
        assert_eq!(&alias_req[..2], &[OP_RADIO_SET_ALIAS, 2]);
        assert_eq!(&alias_req[2..], b"motor-a");
        assert!(radio_set_alias_request(2, "12345678901234567").is_err());
        assert!(radio_set_alias_request(2, "bad\0alias").is_err());

        assert_eq!(
            radio_select_slot_request(5).unwrap(),
            [OP_RADIO_SELECT_SLOT, 5]
        );
        assert_eq!(radio_clear_slot_request(None), [OP_RADIO_CLEAR_SLOT, 0xFF]);
    }
}
