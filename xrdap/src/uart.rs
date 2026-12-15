//! Wi-Fi 无线串口客户端（方案 A）：直连探针的 Raw TCP 3242 字节流端口，支持双向收发与终端/管道桥接。
//! 波特率等串口参数通过控制口 `kOpUartConfig (0x41)` 配置，见 [`crate::raw::control`]。
//!
//! Wi-Fi wireless UART client (Option A): direct raw TCP byte stream to the probe's port 3242,
//! supporting bidirectional I/O and terminal/pipe bridging. Line coding (baud rate, framing) is
//! configured via control op `kOpUartConfig (0x41)` in [`crate::raw::control`].

use std::io::{self, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::lang::tr;
use crate::{trf, Error, Result};

/// 探针无线串口的默认 Raw TCP 端口（mDNS TXT `uart_port` 缺省值）。
///
/// Default raw TCP port of the probe's wireless UART (fallback when mDNS TXT `uart_port` is absent).
pub const DEFAULT_PORT: u16 = 3242;

/// `bridge` 检查 `stop` 标志的轮询间隔。
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// 双向桥接退出的原因。
///
/// Why a UART TCP bridge exited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeExit {
    /// 对端关闭了 TCP 连接。
    ///
    /// The remote probe closed the TCP connection.
    PeerClosed,
    /// 收到停止信号（例如 Ctrl-C）。
    ///
    /// Stopped by signal (e.g. Ctrl-C).
    Stopped,
}

/// 双向桥接的统计结果。
///
/// Byte counts and exit reason of a UART TCP bridge session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeStats {
    /// 发往探针（本地输入 → TCP）的字节数。
    pub tx_bytes: u64,
    /// 从探针收到（TCP → 本地输出）的字节数。
    pub rx_bytes: u64,
    /// 退出原因。
    pub exit: BridgeExit,
}

/// 直连探针 Raw TCP 无线串口（默认端口 3242）的客户端。
///
/// Client for the probe's raw TCP wireless UART stream (default port 3242).
pub struct UartTcp {
    stream: TcpStream,
    peer: String,
}

impl UartTcp {
    /// 连接到探针无线串口的 Raw TCP 端口；`addr` 为 `host` 或 `host:port`，没写端口时补 3242。
    ///
    /// Connect to the probe's raw TCP UART port; `addr` is `host` or `host:port` (default 3242).
    pub fn connect(addr: &str, timeout: Duration) -> Result<Self> {
        let full = with_default_port(addr);
        let mut last_err = None;
        let addrs = full.to_socket_addrs().map_err(|e| {
            Error::Io(trf!(
                "Resolving UART address {full} failed: {e}",
                "解析串口地址 {full} 失败：{e}"
            ))
        })?;
        for sa in addrs {
            match TcpStream::connect_timeout(&sa, timeout) {
                Ok(stream) => {
                    let _ = stream.set_nodelay(true);
                    stream.set_write_timeout(Some(timeout))?;
                    return Ok(Self { stream, peer: full });
                }
                Err(e) => last_err = Some(e),
            }
        }
        Err(Error::Io(trf!(
            "Cannot connect to UART TCP {full}: {}",
            "连不上无线串口 TCP {full}：{}",
            last_err.map(|e| e.to_string()).unwrap_or_else(|| tr(
                "no usable address",
                "没有可用的地址"
            )
            .into())
        )))
    }

    /// 包装一个已连接的 [`TcpStream`]（测试或自定义连接用）。
    ///
    /// Wrap an already-connected [`TcpStream`].
    pub fn from_stream(stream: TcpStream, peer: impl Into<String>) -> Result<Self> {
        let _ = stream.set_nodelay(true);
        Ok(Self {
            stream,
            peer: peer.into(),
        })
    }

    /// 连接目标的字符串描述（`host:port`）。
    ///
    /// Peer address string (`host:port`).
    pub fn peer(&self) -> &str {
        &self.peer
    }

    /// 本地套接字地址。
    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.stream.local_addr()?)
    }

    /// 对端套接字地址。
    pub fn peer_addr(&self) -> Result<SocketAddr> {
        Ok(self.stream.peer_addr()?)
    }

    /// 克隆底层 TCP 连接句柄，便于并发读写。
    pub fn try_clone(&self) -> Result<Self> {
        Ok(Self {
            stream: self.stream.try_clone()?,
            peer: self.peer.clone(),
        })
    }

    /// 关闭连接的读/写方向。
    pub fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        self.stream.shutdown(how)
    }

    /// 取出底层 [`TcpStream`]。
    pub fn into_inner(self) -> TcpStream {
        self.stream
    }

    /// 把 `reader`（如标准输入）与 `writer`（如标准输出）桥接到 Raw TCP 串口字节流：
    /// - 后台线程持续将 `reader` 字节写入 TCP；`reader` 到达 EOF 后停止写入，但不主动关闭连接，
    ///   以兼容管道输入后等待目标回复。
    /// - 当前线程持续将 TCP 收到的字节写入 `writer` 并立即 flush；对端断开或 `stop` 置位后
    ///   干净退出，不会卡死在阻塞的交互式标准输入上。
    ///
    /// Bridge `reader` (e.g. stdin) and `writer` (e.g. stdout) to the raw TCP UART stream:
    /// - A background thread forwards bytes from `reader` to TCP; on reader EOF it stops writing
    ///   without tearing down the TCP connection so piped input can still receive target replies.
    /// - The calling thread forwards TCP bytes to `writer` and flushes immediately; it exits
    ///   cleanly on peer disconnect or `stop` without hanging on a blocking interactive stdin.
    pub fn bridge<R, W>(
        self,
        mut reader: R,
        mut writer: W,
        stop: &AtomicBool,
    ) -> Result<BridgeStats>
    where
        R: Read + Send + 'static,
        W: Write,
    {
        let mut rx_stream = self.stream;
        let mut tx_stream = rx_stream.try_clone()?;
        // 交互式或持续流下不限制单次写超时过短，保持默认阻塞写
        let _ = tx_stream.set_write_timeout(None);
        rx_stream.set_read_timeout(Some(POLL_INTERVAL))?;

        let done = Arc::new(AtomicBool::new(false));
        let tx_finished = Arc::new(AtomicBool::new(false));
        let tx_bytes = Arc::new(AtomicU64::new(0));

        let tx_done = done.clone();
        let tx_fin = tx_finished.clone();
        let tx_cnt = tx_bytes.clone();
        let tx_handle = std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                if tx_done.load(Ordering::SeqCst) {
                    break;
                }
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if tx_done.load(Ordering::SeqCst) {
                            break;
                        }
                        if tx_stream
                            .write_all(&buf[..n])
                            .and_then(|()| tx_stream.flush())
                            .is_err()
                        {
                            break;
                        }
                        tx_cnt.fetch_add(n as u64, Ordering::Relaxed);
                    }
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            tx_fin.store(true, Ordering::SeqCst);
        });

        let mut rx_bytes = 0u64;
        let mut buf = [0u8; 4096];
        let rx_result: Result<BridgeExit> = loop {
            if stop.load(Ordering::SeqCst) {
                break Ok(BridgeExit::Stopped);
            }
            match rx_stream.read(&mut buf) {
                Ok(0) => break Ok(BridgeExit::PeerClosed),
                Ok(n) => {
                    rx_bytes += n as u64;
                    if let Err(e) = writer.write_all(&buf[..n]).and_then(|()| writer.flush()) {
                        break Err(Error::Io(trf!(
                            "Writing UART output failed: {e}",
                            "写入串口输出失败：{e}"
                        )));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                    ) => {}
                Err(e) => {
                    if stop.load(Ordering::SeqCst) {
                        break Ok(BridgeExit::Stopped);
                    }
                    break Err(Error::Io(trf!(
                        "UART TCP receive failed: {e}",
                        "无线串口 TCP 接收失败：{e}"
                    )));
                }
            }
        };

        done.store(true, Ordering::SeqCst);
        let _ = rx_stream.shutdown(Shutdown::Both);

        // 若发送线程已结束或很快结束（例如管道/测试），回收线程；交互式 stdin 阻塞时不卡住退出。
        let join_deadline = Instant::now() + Duration::from_millis(50);
        while !tx_finished.load(Ordering::SeqCst) && Instant::now() < join_deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
        if tx_finished.load(Ordering::SeqCst) {
            let _ = tx_handle.join();
        }

        let exit = rx_result?;
        Ok(BridgeStats {
            tx_bytes: tx_bytes.load(Ordering::Relaxed),
            rx_bytes,
            exit,
        })
    }
}

impl Read for UartTcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for UartTcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stream.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// 没写端口时补上 3242。IPv6 地址写成 `[::1]:3242` 或不带端口的 `::1`。
///
/// Append port 3242 when none is given. Write IPv6 as `[::1]:3242` or a bare `::1`.
pub fn with_default_port(addr: &str) -> String {
    let addr = addr.trim();
    if addr.starts_with('[') {
        if addr.contains("]:") {
            addr.to_string()
        } else {
            format!("{addr}:{DEFAULT_PORT}")
        }
    } else {
        match addr.matches(':').count() {
            0 => format!("{addr}:{DEFAULT_PORT}"),
            1 => addr.to_string(),
            _ => format!("[{addr}]:{DEFAULT_PORT}"),
        }
    }
}

/// 取出地址的主机部分并替换成指定端口（用于从 TCP DAP 3241 地址推导无线串口 3242 地址，或反之）。
///
/// Extract the host part of an address and format it with `port` (used to derive the 3242 UART
/// address from a 3241 DAP address, or vice versa).
pub fn replace_port(addr: &str, port: u16) -> String {
    let addr = addr.trim();
    if let Some(rest) = addr.strip_prefix('[') {
        if let Some((host, _)) = rest.split_once(']') {
            return format!("[{host}]:{port}");
        }
    }
    match addr.matches(':').count() {
        0 => format!("{addr}:{port}"),
        1 => {
            let (host, maybe_port) = addr.rsplit_once(':').expect("已检查冒号数量");
            if maybe_port.parse::<u16>().is_ok() {
                format!("{host}:{port}")
            } else {
                format!("{addr}:{port}")
            }
        }
        _ => format!("[{addr}]:{port}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::net::TcpListener;

    #[test]
    fn default_and_replace_port() {
        assert_eq!(with_default_port("192.168.1.20"), "192.168.1.20:3242");
        assert_eq!(with_default_port("192.168.1.20:4000"), "192.168.1.20:4000");
        assert_eq!(
            with_default_port("xrdap-aabbcc.local"),
            "xrdap-aabbcc.local:3242"
        );
        assert_eq!(with_default_port("[::1]"), "[::1]:3242");
        assert_eq!(with_default_port("[::1]:3333"), "[::1]:3333");
        assert_eq!(with_default_port("::1"), "[::1]:3242");

        assert_eq!(replace_port("192.168.1.20:3241", 3242), "192.168.1.20:3242");
        assert_eq!(replace_port("192.168.1.20", 3241), "192.168.1.20:3241");
        assert_eq!(replace_port("[::1]:3241", 3242), "[::1]:3242");
        assert_eq!(replace_port("::1", 3242), "[::1]:3242");
    }

    #[test]
    fn tcp_uart_bidirectional_loopback_and_peer_close() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut got = vec![0u8; 11];
            s.read_exact(&mut got).unwrap();
            assert_eq!(&got, b"hello uart\n");
            s.write_all(b"echo: hello uart\n").unwrap();
            s.flush().unwrap();
            // 关闭连接以验证客户端干净退出
            let _ = s.shutdown(Shutdown::Both);
        });

        let client = UartTcp::connect(&addr.to_string(), Duration::from_secs(2)).unwrap();
        let stop = AtomicBool::new(false);
        let mut out = Vec::new();
        let stats = client
            .bridge(Cursor::new(b"hello uart\n".to_vec()), &mut out, &stop)
            .unwrap();
        server.join().unwrap();

        assert_eq!(stats.exit, BridgeExit::PeerClosed);
        assert_eq!(stats.tx_bytes, 11);
        assert_eq!(stats.rx_bytes, 17);
        assert_eq!(out, b"echo: hello uart\n");
    }

    #[test]
    fn tcp_uart_stops_cleanly_on_ctrl_c_flag() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.write_all(b"ready\n");
            let mut buf = [0u8; 64];
            while let Ok(n) = s.read(&mut buf) {
                if n == 0 {
                    break;
                }
            }
        });

        let client = UartTcp::connect(&addr.to_string(), Duration::from_secs(2)).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let stopper = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            flag.store(true, Ordering::SeqCst);
        });

        let mut out = Vec::new();
        let stats = client.bridge(io::empty(), &mut out, &stop).unwrap();
        stopper.join().unwrap();
        server.join().unwrap();

        assert_eq!(stats.exit, BridgeExit::Stopped);
        assert_eq!(out, b"ready\n");
    }
}
