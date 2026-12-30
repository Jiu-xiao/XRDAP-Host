//! 对着模拟探针（经 TCP，和真探针的 3241 端口一样）跑 xrdap 的各个命令，检查输出。

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use clap::Parser;
use xrdap::addr::Spec;
use xrdap::open::{open, OpenOptions};
use xrdap_sim::Sim;
use xrdap_tool::cli::{cmd_watch, run, Cli, WatchOpts};

fn elf() -> String {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../xrdap/tests/fixtures/types.elf")
        .to_string_lossy()
        .into_owned()
}

/// 装好 types.elf 初值、在 TCP 上等连接的模拟探针，和它的地址。
fn sim() -> (Sim, String) {
    let sim = Sim::new();
    sim.load_elf(&std::fs::read(elf()).unwrap());
    let host = sim.serve_tcp().to_string();
    (sim, host)
}

fn addr_of(name: &str) -> u32 {
    let mut syms = xrdap::elf::load(std::path::Path::new(&elf())).unwrap();
    xrdap::expr::Resolver::new(&mut syms)
        .resolve(name)
        .unwrap()
        .direct_addr()
        .unwrap()
}

/// 跑一个命令，返回它的输出；失败时错误里带上已经输出的文字。
fn xrdap(host: &str, args: &[&str]) -> Result<String, String> {
    let mut out = Vec::new();
    let r = xrdap_to(host, args, &mut out, &AtomicBool::new(false));
    let text = String::from_utf8(out).unwrap();
    r.map(|()| text.clone()).map_err(|e| format!("{text}{e}"))
}

fn xrdap_to(
    host: &str,
    args: &[&str],
    out: &mut dyn Write,
    stop: &AtomicBool,
) -> Result<(), String> {
    // Wi-Fi 和 radio 的探针选项在各自的子命令下。
    let at = if matches!(args.first(), Some(&("wifi" | "radio"))) {
        2
    } else {
        1
    };
    let mut argv = vec!["xrdap"];
    argv.extend_from_slice(&args[..at]);
    argv.extend_from_slice(&["-p", host]);
    argv.extend_from_slice(&args[at..]);
    let cli = Cli::try_parse_from(argv).map_err(|e| e.to_string())?;
    let mut err = Vec::new();
    run(cli, out, &mut err, stop).map_err(|e| format!("错误：{e}"))
}

#[test]
fn radio_route_reads_back_identity_and_preserves_machine_output() {
    use xrdap::raw::control::{OP_RADIO_SELECT_SLOT, OP_RADIO_SET_ROLE};

    let (sim, host) = sim();
    sim.enable_radio_slots(0, 3, [false; 8]);
    let change_route = |link_id| {
        xrdap(
            &host,
            &[
                "radio",
                "route",
                "host",
                "--slot",
                "1",
                "--mac",
                "aa0000000001",
                "--link",
                link_id,
            ],
        )
    };
    // Wrong binding must fail without selecting the target or persisting a role.
    assert!(change_route("00001000").is_err());
    assert!(!sim
        .control_requests()
        .iter()
        .any(|r| { matches!(r.first(), Some(&OP_RADIO_SELECT_SLOT | &OP_RADIO_SET_ROLE)) }));
    let table = "peer 0 AA0000000000 00001000\npeer 1 AA0000000001 00001001\n";
    assert_eq!(
        change_route("00001001").unwrap(),
        format!("route HOST 1 0\n{table}")
    );
    assert_eq!(
        xrdap(&host, &["radio", "route"]).unwrap(),
        format!("route HOST 1 0\n{table}"),
    );
    assert_eq!(
        xrdap(&host, &["radio", "route", "local"]).unwrap(),
        format!("route LOCAL 1 0\n{table}"),
    );
}

#[test]
fn radio_cycle_and_alias_round_trip() {
    let (sim, host) = sim();
    assert!(xrdap(&host, &["radio", "cycle"]).is_err());
    sim.enable_radio_slots(0, 3, [true; 8]);
    assert_eq!(xrdap(&host, &["radio", "cycle"]).unwrap(), "paired\n");
    assert_eq!(
        xrdap(&host, &["radio", "cycle", "limit", "3"]).unwrap(),
        "limit 3\n"
    );
    assert_eq!(xrdap(&host, &["radio", "cycle"]).unwrap(), "limit 3\n");
    assert!(xrdap(&host, &["radio", "alias", "1", "bench-a"]).is_ok());
    assert!(xrdap(&host, &["radio", "alias", "0", "bench-a"]).is_err());
    assert!(xrdap(&host, &["radio", "select", "bench-a"]).is_ok());
    assert!(xrdap(&host, &["radio", "alias", "1"]).is_ok());
    assert!(xrdap(&host, &["radio", "select", "bench-a"]).is_err());
    assert!(xrdap(&host, &["radio", "route", "host", "--alias", "bench-a"]).is_err());
}

#[test]
fn info_shows_probe_and_target() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (_sim, host) = sim();
    let out = xrdap(&host, &["info"]).unwrap();
    assert!(out.contains("厂商扩展：版本 2"), "{out}");
    assert!(out.contains("DPIDR 0x2BA01477"), "{out}");
    assert!(out.contains(xrdap_sim::SERIAL), "{out}");
}

#[test]
fn read_values_and_item_errors() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (_sim, host) = sim();
    let out = xrdap(
        &host,
        &[
            "read",
            "--elf",
            &elf(),
            "s8",
            "big",
            "***(uint32_t***)chain_p1",
            "*null_p1",
            "*bad_p1",
        ],
    )
    .unwrap();
    let lines: Vec<&str> = out.lines().collect();
    assert!(
        lines[0].starts_with("s8") && lines[0].ends_with("= -7 (0xF9)"),
        "{out}"
    );
    assert!(
        lines[1].ends_with("= 1234605616436508552 (0x1122334455667788)"),
        "{out}"
    );
    assert!(lines[2].ends_with("= 3405691582 (0xCAFEBABE)"), "{out}");
    assert!(lines[3].contains("第 1 级指针 null_p1 为空"), "{out}");
    assert!(lines[4].contains("SWD 出错"), "{out}");
}

#[test]
fn read_types_and_raw() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (_sim, host) = sim();
    let elf = elf();
    let out = xrdap(
        &host,
        &[
            "read",
            "--elf",
            &elf,
            "motor[1].pid->out",
            "state.voltage",
            "motor[0].mode",
            "s8",
            "0x2000007c:u32",
        ],
    )
    .unwrap();
    assert!(out.contains("motor[1].pid->out = -3.75"), "{out}");
    assert!(out.contains("= 3.3"), "{out}");
    assert!(out.contains("MODE_RUN (1)"), "{out}");
    assert!(out.contains("= -7 (0xF9)"), "{out}");
    assert!(out.contains("0x2000007c:u32    = 12345"), "{out}");
    let e = xrdap(&host, &["read", "--elf", &elf, "motor[0].flags.error"]).unwrap_err();
    assert!(e.contains("位域"), "{e}");
    let e = xrdap(&host, &["read", "counter"]).unwrap_err();
    assert!(e.contains("--elf"), "{e}");
}

#[test]
fn write_and_read_back() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    let elf = elf();
    let out = xrdap(
        &host,
        &[
            "write",
            "--elf",
            &elf,
            "motor[1].pid->out=2.5",
            "motor[0].speed=-3",
            "counter=0x10",
        ],
    )
    .unwrap();
    assert!(out.contains("motor[1].pid->out ← 2.5，读回 2.5"), "{out}");
    assert!(out.contains("读回 -3 (0xFFFD)"), "{out}");
    assert!(out.contains("读回 16 (0x00000010)"), "{out}");
    assert_eq!(sim.peek(addr_of("counter"), 4), 16u32.to_le_bytes());
    let e = xrdap(&host, &["write", "--elf", &elf, "s8=200"]).unwrap_err();
    assert!(e.contains("超出 1 字节的范围"), "{e}");
    let e = xrdap(&host, &["write", "--elf", &elf, "null_pid->kp=1"]).unwrap_err();
    assert!(e.contains("null_pid 为空"), "{e}");
    // cv 是 const，在 Flash 里，写不进去
    let e = xrdap(&host, &["write", "--elf", &elf, "cv=1"]).unwrap_err();
    assert!(e.contains("写入失败"), "{e}");
}

#[test]
fn watch_prints_and_writes_csv() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    sim.add_counter(addr_of("counter"), 4, 1000);
    let csv = std::env::temp_dir().join(format!("xrdap-test-{}.csv", std::process::id()));
    let csv_s = csv.to_string_lossy().into_owned();
    let out = xrdap(
        &host,
        &[
            "watch",
            "--elf",
            &elf(),
            "counter",
            "state.count@10",
            "state.pair.lo@5:2",
            "*null_p1@20",
            "--period",
            "1ms",
            "--duration",
            "0.3",
            "--csv",
            &csv_s,
        ],
    )
    .unwrap();
    assert!(out.contains("采样 4 个变量，周期 1000 µs"), "{out}");
    assert!(out.contains("state.pair.lo 每 5 拍采一次，相位 2"), "{out}");
    assert!(out.contains("帧序号缺口 0"), "{out}");
    let phase_b: u64 = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("state.count 每 10 拍采一次，相位 "))
        .unwrap()
        .parse()
        .unwrap();
    let text = std::fs::read_to_string(&csv).unwrap();
    let _ = std::fs::remove_file(&csv);
    let mut lines = text.lines();
    assert_eq!(
        lines.next().unwrap(),
        "host_time,t,sample_tick,counter,state.count,state.pair.lo,*null_p1"
    );
    let rows: Vec<Vec<&str>> = lines.map(|l| l.split(',').collect()).collect();
    assert!(rows.len() > 250, "{} 行", rows.len());
    for r in &rows {
        let k: u64 = r[2].parse().unwrap();
        assert!(!r[3].is_empty());
        assert_eq!(r[4].is_empty(), !(k + phase_b).is_multiple_of(10), "k={k}");
        assert_eq!(r[5].is_empty(), !(k + 2).is_multiple_of(5), "k={k}");
        if !r[5].is_empty() {
            assert_eq!(r[5], "4369");
        }
        if !r[6].is_empty() {
            assert_eq!(r[6], "ERR");
        }
    }
    // 时间列：探针每拍 1 ms，主机时间按同一个偏移换算
    let t1: f64 = rows[1][1].parse().unwrap();
    assert!((t1 - 0.001).abs() < 1e-9);
    let h0: f64 = rows[0][0].parse().unwrap();
    let h1: f64 = rows[1][0].parse().unwrap();
    // 偏移量可能在两次 SUB_READ 之间更新，差值在半个往返时间之内
    assert!((h1 - h0 - 0.001).abs() < 5e-4);
}

/// 协议文档 3.5：探针不估计耗时；跳拍时提示加长周期、加分频或减少变量。
#[test]
fn watch_warns_when_not_keeping_up() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    sim.skip_every(Some(5));
    let out = xrdap(
        &host,
        &[
            "watch",
            "--elf",
            &elf(),
            "counter",
            "--period",
            "1ms",
            "--duration",
            "0.1",
        ],
    )
    .unwrap();
    assert!(out.contains(xrdap::watch::Lag::Swd.advice()), "{out}");
}

/// 协议文档 3.1：探针不仲裁，另一条链路连接着也照样执行；它在采样时 DAP_Connect 得到 `FF`，
/// 命令报告探针正在采样，它的采样不停。
#[test]
fn only_sampling_on_another_link_refuses_a_command() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    let mut other = xrdap::dap::Probe::new(Box::new(sim.link()), Duration::from_secs(2));
    other.connect(4_000_000).unwrap();
    xrdap(&host, &["read", "0x2000007c:u32"]).unwrap();
    // 这条命令退出时发了 DAP_Disconnect，它结束任何链路上的连接
    other.connect(4_000_000).unwrap();
    let item = xrdap::raw::vendor::SubItem {
        item: xrdap::Item::direct(0, 4, 0x2000_0000),
        div: 1,
        phase: 0,
    };
    other.sub_start(1000, 0, &[item]).unwrap();
    let e = xrdap(&host, &["read", "0x2000007c:u32"]).unwrap_err();
    assert!(e.contains("探针正在采样"), "{e}");
    assert!(sim.is_sampling());
}

/// 协议文档 3.7：wifi status 显示最近一次清除的来源和本次启动原因；清除带确认字节。
#[test]
fn wifi_status_shows_history() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    xrdap(&host, &["wifi", "set", "lab", "12345678"]).unwrap();
    xrdap(&host, &["wifi", "clear"]).unwrap();
    assert!(sim.wifi_ssid().is_empty());
    let out = xrdap(&host, &["wifi", "status"]).unwrap();
    assert!(out.contains("最近一次清除热点参数：0x86 清除命令"), "{out}");
    assert!(out.contains("本次启动原因：上电"), "{out}");
}

#[test]
fn watch_stops_on_ctrl_c() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    let mut probe = open(&Spec::parse(&host), &OpenOptions::default()).unwrap();
    probe.connect(4_000_000).unwrap();
    let mut syms = xrdap::elf::load(std::path::Path::new(&elf())).unwrap();
    let t = xrdap::expr::Resolver::new(&mut syms)
        .resolve("counter")
        .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let watcher = sim.clone();
    let h = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(150));
        assert!(watcher.is_sampling());
        flag.store(true, Ordering::SeqCst);
    });
    let opts = WatchOpts {
        period_us: 500,
        csv: None,
        duration: None,
        stop_on_full: false,
        print_all: true,
    };
    let mut out = Vec::new();
    let mut err = Vec::new();
    cmd_watch(
        &mut probe,
        vec![(t, 1, None)],
        &opts,
        &mut out,
        &mut err,
        &stop,
    )
    .unwrap();
    h.join().unwrap();
    assert!(!sim.is_sampling());
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("已停止"), "{text}");
    // --all 时每帧一行
    let frames = text
        .lines()
        .filter(|l| l.trim_start().starts_with("0.") || l.trim_start().starts_with("1."))
        .count();
    assert!(frames > 100, "{frames}");
}

#[test]
fn no_command_means_gui() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let cli = Cli::try_parse_from(["xrdap"]).unwrap();
    assert!(cli.cmd.is_none());
}

/// 每个子命令只收自己的选项，用不到的选项是参数错误。
#[test]
fn options_belong_to_their_commands() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let parse = |args: &[&str]| {
        Cli::try_parse_from(args)
            .map(|_| ())
            .map_err(|e| e.to_string())
    };
    assert!(parse(&["xrdap", "list", "--clock", "1M"]).is_err());
    assert!(parse(&["xrdap", "list", "-p", "COM3"]).is_err());
    assert!(parse(&["xrdap", "info", "--elf", "app.elf"]).is_err());
    assert!(parse(&["xrdap", "halt", "--elf", "app.elf"]).is_err());
    assert!(parse(&["xrdap", "share", "openocd", "--clock", "1M"]).is_err());
    assert!(parse(&["xrdap", "wifi", "status", "--elf", "app.elf"]).is_err());
    assert!(parse(&["xrdap", "vars"]).is_err(), "vars 必须有 --elf");
    // 选项写在子命令前面也不行
    assert!(parse(&["xrdap", "-p", "COM3", "info"]).is_err());
    assert!(
        parse(&["xrdap", "read", "-p", "COM3", "--clock", "1M", "--elf", "a.elf", "x"]).is_ok()
    );
    assert!(parse(&["xrdap", "wifi", "set", "-p", "COM3", "lab", "12345678"]).is_ok());
    assert!(parse(&["xrdap", "wifi", "set", "lab", "--password-stdin"]).is_ok());
    assert!(parse(&[
        "xrdap",
        "wifi",
        "set",
        "lab",
        "12345678",
        "--password-stdin"
    ])
    .is_err());
    assert!(parse(&[
        "xrdap",
        "share",
        "usbip",
        "-p",
        "COM3",
        "--listen",
        "0.0.0.0:3240"
    ])
    .is_ok());
    assert!(parse(&["xrdap", "diag", "-p", "COM3", "--remote"]).is_ok());
    assert!(parse(&["xrdap", "diag", "--elf", "app.elf"]).is_err());
    assert!(parse(&[
        "xrdap",
        "uart",
        "--addr",
        "192.168.1.20:3242",
        "--baud",
        "921600",
        "--data-bits",
        "8",
        "--parity",
        "even",
        "--stop-bits",
        "2",
        "--config-only"
    ])
    .is_ok());
    assert!(parse(&["xrdap", "uart", "--baud", "50"]).is_err());
    assert!(parse(&["xrdap", "uart", "--data-bits", "9"]).is_err());
    assert!(parse(&["xrdap", "uart", "--parity", "bogus"]).is_err());
    assert!(parse(&["xrdap", "uart", "--stop-bits", "3"]).is_err());
}

/// 只在要用的命令加载 --elf；info、halt 这些命令不看 ELF。
#[test]
fn commands_without_symbols_ignore_no_elf() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    assert!(xrdap(&host, &["halt"]).unwrap().contains("已停住"));
    assert!(sim.is_halted());
    let out = xrdap(&host, &["wifi", "set", "lab", "12345678"]).unwrap();
    assert!(out.contains("lab"), "{out}");
    assert_eq!(sim.wifi_ssid(), "lab");
}

/// 把写进来的文字一行一行送到通道，测试边运行边看输出。
struct Lines(mpsc::Sender<String>, Vec<u8>);

impl Write for Lines {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.1.extend_from_slice(buf);
        while let Some(i) = self.1.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.1.drain(..=i).collect();
            let _ = self.0.send(String::from_utf8_lossy(&line).into_owned());
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn share_openocd_answers_dap_info_until_stopped() {
    // 这些测试核对中文输出
    xrdap::lang::set_chinese(true);
    use std::io::Read;
    use std::net::TcpStream;

    let (_sim, host) = sim();
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let (tx, rx) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut out = Lines(tx, Vec::new());
        xrdap_to(
            &host,
            &["share", "openocd", "--listen", "127.0.0.1:0"],
            &mut out,
            &flag,
        )
    });
    let next = || {
        rx.recv_timeout(Duration::from_secs(5))
            .expect("share 没有输出")
    };
    let port = loop {
        let line = next();
        if let Some(p) = line.split("cmsis-dap tcp port ").nth(1) {
            break p.trim().to_string();
        }
    };
    let mut c = TcpStream::connect(format!("127.0.0.1:{port}")).unwrap();
    // DAP_Info(厂商)
    c.write_all(b"DAP\0\x02\x00\x01\x00\x00\x01").unwrap();
    let mut hdr = [0u8; 8];
    c.read_exact(&mut hdr).unwrap();
    let len = u16::from_le_bytes([hdr[4], hdr[5]]) as usize;
    let mut resp = vec![0u8; len];
    c.read_exact(&mut resp).unwrap();
    assert_eq!(&resp[..2], [0x00, 7]);
    assert_eq!(&resp[2..8], b"XRobot");
    while !next().contains("已连接") {}
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap().unwrap();
}

#[test]
fn diag_prints_local_and_remote_stats() {
    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();
    sim.set_diag(xrdap::DiagInfo {
        flags: xrdap::raw::control::DIAG_FLAG_WIFI_CONNECTED,
        free_heap: 150_000,
        min_free_heap: 120_000,
        uptime_ms: 5_432,
        radio_tx: 11,
        radio_rx: 22,
        radio_err: 3,
        uart_tx_bytes: 4096,
        uart_rx_bytes: 8192,
        uart_tx_drop: 4,
        uart_rx_drop: 5,
        uart_retries: 6,
    });
    let out = xrdap(&host, &["diag"]).unwrap();
    assert!(out.contains("堆：空闲 150000 B，最低 120000 B"), "{out}");
    assert!(out.contains("射频：发 11，收 22，错 3"), "{out}");
    assert!(
        out.contains("串口：发 4096 B，收 8192 B，发丢 4 B，收丢 5 B，重传 6"),
        "{out}"
    );

    // --remote 经 0x30 转发查远端探针诊断
    sim.set_remote_diag(Some(xrdap::DiagInfo {
        flags: xrdap::raw::control::DIAG_FLAG_RADIO_RUNNING
            | xrdap::raw::control::DIAG_FLAG_UART_REMOTE,
        free_heap: 33_333,
        min_free_heap: 22_222,
        uptime_ms: 1_234,
        radio_tx: 99,
        radio_rx: 88,
        radio_err: 1,
        uart_tx_bytes: 512,
        uart_rx_bytes: 1024,
        uart_tx_drop: 0,
        uart_rx_drop: 0,
        uart_retries: 2,
    }));
    let remote_out = xrdap(&host, &["diag", "--remote"]).unwrap();
    assert!(remote_out.contains("经 0x30 转发远端"), "{remote_out}");
    assert!(
        remote_out.contains("堆：空闲 33333 B，最低 22222 B"),
        "{remote_out}"
    );
    assert!(
        remote_out.contains("射频：发 99，收 88，错 1"),
        "{remote_out}"
    );
}

#[test]
fn uart_config_only_and_tcp_bridge_loopback() {
    use std::io::Cursor;
    use xrdap_tool::cli::{cmd_uart_with_input, Cmd};

    xrdap::lang::set_chinese(true);
    let (sim, host) = sim();

    // 1. --config-only 查询默认配置
    let q = xrdap(&host, &["uart", "--config-only"]).unwrap();
    assert!(q.contains("115200 8N1"), "{q}");

    // 2. --config-only 下发全量配置
    let s = xrdap(
        &host,
        &[
            "uart",
            "--baud",
            "921600",
            "--data-bits",
            "8",
            "--parity",
            "even",
            "--stop-bits",
            "2",
            "--config-only",
        ],
    )
    .unwrap();
    assert!(s.contains("921600 8E2"), "{s}");
    assert_eq!(sim.uart_config().baud, 921_600);
    assert_eq!(sim.uart_config().parity, xrdap::UartParity::Even);
    assert_eq!(sim.uart_config().stop_bits, xrdap::UartStopBits::Two);

    // 3. 只改 --baud 时保留已有校验/停止位
    let s2 = xrdap(&host, &["uart", "--baud", "460800", "--config-only"]).unwrap();
    assert!(s2.contains("460800 8E2"), "{s2}");
    assert_eq!(sim.uart_config().baud, 460_800);
    assert_eq!(sim.uart_config().parity, xrdap::UartParity::Even);

    // 4. 同时下发 0x41 波特率并直连 Raw TCP 串口字节流（stdout 只含原始串口字节，状态信息走 stderr）
    let uart_addr = sim.serve_uart_tcp(b"BOOT\n".to_vec()).to_string();
    let cli = Cli::try_parse_from([
        "xrdap", "uart", "-p", &host, "--addr", &uart_addr, "--baud", "230400",
    ])
    .unwrap();
    let Cmd::Uart { opts } = cli.cmd.unwrap() else {
        panic!("expected Cmd::Uart");
    };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let stopper = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        flag.store(true, Ordering::SeqCst);
    });
    let mut out = Vec::new();
    let mut err = Vec::new();
    cmd_uart_with_input(
        &opts,
        Cursor::new(b"ping-from-host\n".to_vec()),
        &mut out,
        &mut err,
        &stop,
    )
    .unwrap();
    stopper.join().unwrap();

    assert_eq!(sim.uart_config().baud, 230_400);
    assert_eq!(out, b"BOOT\nping-from-host\n");
    let err_text = String::from_utf8(err).unwrap();
    assert!(err_text.contains("230400 8E2"), "{err_text}");
    assert!(err_text.contains("已连接无线串口 TCP"), "{err_text}");
    assert!(err_text.contains("已停止"), "{err_text}");

    // 5. 初始查询失败时不应用默认值覆盖探针现有参数
    let prev_cfg = sim.uart_config();
    let req_before = sim.control_requests().len();
    assert!(xrdap(
        &host,
        &["uart", "--baud", "115200", "--remote", "--config-only"]
    )
    .is_err());
    assert_eq!(sim.uart_config(), prev_cfg);
    assert_eq!(sim.control_requests().len(), req_before + 1);
}
