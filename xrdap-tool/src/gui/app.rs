//! 界面：左边连接、ELF、变量搜索；中间采样控制、监视表、曲线；底部日志。
//! `App` 是唯一的状态持有者；各块界面在 `panels/`，数据类型在 `model.rs`。

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use xrdap::cortex::{AfterReset, CoreStatus};
use xrdap::flash::{FlashProgress, FlashReport};
use xrdap::lang::tr;
use xrdap::share::Event as ShareEvent;
use xrdap::trf;
use xrdap::types::SymbolTable;
use xrdap::watch::{HostFrame, Stats};
use xrdap::ItemResult;
use xrdap::WifiStatus;

use super::csv_viewer::analysis::AnalysisScope;
use super::csv_viewer::{is_csv_file, CsvViewer};
use super::model::{Csv, DerivedCurve, Found, MathOp, ShareState, VarRow, VarTree, Watch};
use super::panels::{ElfLoaded, LiveAnalysisTab, SavedWatch};
use super::plot::PlotView;
use super::theme::{self, Choice};
use super::window_frame;
use super::worker::{self, Cmd, CoreCmd, Event, Op, RadioPanelData};

const LOG_LINES: usize = 300;
/// 顶栏左右、上下的内边距。
const BAR_MARGIN_X: i8 = 16;
const BAR_MARGIN_Y: i8 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AppMode {
    Live,
    Csv,
}

pub struct App {
    pub(super) ctx: egui::Context,
    pub(super) tx: Option<Sender<Cmd>>,
    pub(super) rx: Receiver<Event>,
    pub(super) worker: Option<JoinHandle<()>>,
    pub(super) started: Instant,

    /// 找到的探针和其他串口；`finding` 不为空时正在后台找
    pub(super) found: Found,
    pub(super) finding: Option<Receiver<Found>>,
    /// 探针说明，和命令行的 -p 写法相同；空为自动选择
    pub(super) probe_spec: String,
    pub(super) baud: String,
    pub(super) clock: String,
    pub(super) connecting: bool,
    pub(super) connected: bool,
    pub(super) target_connected: bool,
    pub(super) target_busy: bool,
    pub(super) target_error: Option<String>,
    pub(super) probe_desc: String,
    pub(super) target_desc: String,
    pub(super) core_info: String,
    pub(super) core: Option<Result<CoreStatus, String>>,
    pub(super) core_busy: bool,
    pub(super) last_core_poll: Instant,
    /// 正在共享为 USB DAP 时的状态；None 为没有共享
    pub(super) share: Option<ShareState>,
    pub(super) share_busy: bool,
    /// 探针报告的 Wi-Fi 状态；None 为还没有查询
    pub(super) wifi: Option<Result<WifiStatus, String>>,
    pub(super) wifi_ssid: String,
    pub(super) wifi_password: String,
    pub(super) wifi_busy: bool,
    pub(super) radio: Option<Result<RadioPanelData, String>>,
    pub(super) radio_busy: bool,
    pub(super) radio_aliases: [String; 8],

    pub(super) elf_path: String,
    /// 后台正在读的 ELF；读完前不能开始采样
    pub(super) elf_loading: Option<Receiver<ElfLoaded>>,
    pub(super) flash_follow_elf: bool,
    pub(super) flash_path: String,
    pub(super) flash_bin_base: String,
    pub(super) flash_chip_erase: bool,
    pub(super) flash_smart_skip: bool,
    pub(super) flash_reset_after: bool,
    pub(super) flash_busy: bool,
    pub(super) flash_progress: Option<FlashProgress>,
    pub(super) flash_result: Option<Result<FlashReport, String>>,
    pub(super) flash_cancel: Arc<AtomicBool>,
    /// 等 ELF 读完再恢复的监视项（启动时从设置里读出来的）
    pub(super) restore: Vec<SavedWatch>,
    pub(super) syms: SymbolTable,
    pub(super) vars: Vec<VarRow>,
    /// 打开着的成员树
    pub(super) tree: Option<VarTree>,
    /// 左栏滚动区：内容顶边和可见高度，变量列表按它定高
    pub(super) left_view: (f32, f32),
    pub(super) search: String,
    pub(super) expr: String,
    pub(super) user_only: bool,

    pub(super) watches: Vec<Watch>,
    pub(super) next_id: u64,
    pub(super) read_ids: HashMap<u64, Vec<u64>>,
    pub(super) next_tag: u64,

    pub(super) period: String,
    pub(super) stop_on_full: bool,
    pub(super) starting: bool,
    pub(super) sampling: bool,
    pub(super) run_ids: Vec<u64>,
    pub(super) stats: Stats,
    pub(super) rate: f64,
    pub(super) rate_mark: Option<(Instant, u64)>,
    pub(super) t0_probe: Option<u64>,
    pub(super) t_last: Option<f64>,
    pub(super) window_s: f64,
    pub(super) paused: bool,
    pub(super) plot: PlotView,
    pub(super) csv: Option<Csv>,
    /// CSV 默认保存目录（空表示每次弹窗选择）
    pub(super) csv_dir: String,
    /// CSV 文件名前缀（实际文件名附加本地时间戳，重名时自动加 `_2`、`_3`）
    pub(super) csv_prefix: String,
    /// 设好默认目录后点击录制时直接开始、不弹窗
    pub(super) csv_auto: bool,
    /// 是否打开 CSV 录制设置浮窗
    pub(super) csv_settings_open: bool,

    pub(super) log: VecDeque<String>,
    /// 是否打开实时数据分析面板
    pub(super) analysis_open: bool,
    pub(super) analysis_tab: LiveAnalysisTab,
    pub(super) live_analysis_scope: AnalysisScope,
    /// 两线求差与公式衍生曲线
    pub(super) derived: Vec<DerivedCurve>,
    pub(super) diff_a_id: Option<u64>,
    pub(super) diff_b_id: Option<u64>,
    pub(super) diff_op: MathOp,
    pub(super) diff_chart: u8,
    pub(super) live_formula_name: String,
    pub(super) live_formula_expr: String,
    pub(super) live_formula_chart: u8,
    pub(super) live_formula_error: Option<String>,
    pub(super) live_fft_id: Option<u64>,
    pub(super) live_fft_db: bool,
    pub(super) live_step_id: Option<u64>,
    pub(super) live_step_ref_id: Option<u64>,
    pub(super) live_step_target_text: String,
    pub(super) live_step_settle_pct: f64,
    /// 亮暗主题的选择
    pub(super) theme: Choice,
    /// 当前主视图：实时调试或离线 CSV 分析
    pub(super) mode: AppMode,
    /// 离线 CSV 波形分析视图
    pub(super) csv_viewer: CsvViewer,
    /// 最近一次停止录制的 CSV 文件路径（便于一键打开分析）
    pub(super) last_csv_path: Option<PathBuf>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let fonts = super::fonts::install(&cc.egui_ctx);
        let mut app = Self::with_settings(cc.egui_ctx.clone(), worker::SHARE_LISTEN, |k| {
            cc.storage.and_then(|s| s.get_string(k))
        });
        theme::install(&cc.egui_ctx, &fonts.families, app.theme);
        app.log(fonts.summary);
        app.start_finding();
        app
    }

    /// 按保存的设置建立界面状态，启动后台线程，在后台开始读 ELF。
    /// `share_listen` 是共享为 USB DAP 时的监听地址。
    pub(super) fn with_settings(
        ctx: egui::Context,
        share_listen: &'static str,
        get: impl Fn(&str) -> Option<String>,
    ) -> Self {
        let (tx, worker_rx) = channel();
        let (worker_tx, rx) = channel();
        let repaint = ctx.clone();
        let worker = std::thread::Builder::new()
            .name("xrdap-worker".into())
            .spawn(move || {
                worker::run(
                    worker_rx,
                    worker_tx,
                    move || repaint.request_repaint(),
                    share_listen,
                )
            })
            .expect("启动后台线程");
        let mut app = App {
            ctx,
            tx: Some(tx),
            rx,
            worker: Some(worker),
            started: Instant::now(),
            found: Found::default(),
            finding: None,
            probe_spec: get("xrdap.probe").unwrap_or_default(),
            baud: get("xrdap.serial_baud").unwrap_or_default(),
            clock: get("xrdap.clock").unwrap_or_else(|| "4M".into()),
            connecting: false,
            connected: false,
            target_connected: false,
            target_busy: false,
            target_error: None,
            probe_desc: String::new(),
            target_desc: String::new(),
            core_info: String::new(),
            core: None,
            core_busy: false,
            last_core_poll: Instant::now(),
            share: None,
            share_busy: false,
            wifi: None,
            wifi_ssid: String::new(),
            wifi_password: String::new(),
            wifi_busy: false,
            radio: None,
            radio_busy: false,
            radio_aliases: Default::default(),
            elf_path: get("xrdap.elf").unwrap_or_default(),
            elf_loading: None,
            flash_follow_elf: true,
            flash_path: String::new(),
            flash_bin_base: "0x08000000".into(),
            flash_chip_erase: false,
            flash_smart_skip: true,
            flash_reset_after: true,
            flash_busy: false,
            flash_progress: None,
            flash_result: None,
            flash_cancel: Arc::new(AtomicBool::new(false)),
            restore: Vec::new(),
            syms: SymbolTable::new(),
            vars: Vec::new(),
            tree: None,
            left_view: (0.0, 0.0),
            search: String::new(),
            expr: String::new(),
            user_only: get("xrdap.user_only").is_some_and(|v| v == "1"),
            watches: Vec::new(),
            next_id: 0,
            read_ids: HashMap::new(),
            next_tag: 0,
            period: get("xrdap.period").unwrap_or_else(|| "1ms".into()),
            stop_on_full: false,
            starting: false,
            sampling: false,
            run_ids: Vec::new(),
            stats: Stats::default(),
            rate: 0.0,
            rate_mark: None,
            t0_probe: None,
            t_last: None,
            window_s: get("xrdap.window")
                .and_then(|v| v.parse().ok())
                .unwrap_or(10.0),
            paused: false,
            plot: PlotView {
                normalize: get("xrdap.normalize").is_some_and(|v| v == "1"),
                ..Default::default()
            },
            csv: None,
            csv_dir: get("xrdap.csv_dir").unwrap_or_default(),
            csv_prefix: get("xrdap.csv_prefix")
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "xrdap".into()),
            csv_auto: get("xrdap.csv_auto").is_none_or(|v| v != "0"),
            csv_settings_open: false,
            log: VecDeque::new(),
            analysis_open: false,
            analysis_tab: LiveAnalysisTab::Stats,
            live_analysis_scope: AnalysisScope::Window,
            derived: Vec::new(),
            diff_a_id: None,
            diff_b_id: None,
            diff_op: MathOp::Sub,
            diff_chart: 1,
            live_formula_name: String::new(),
            live_formula_expr: String::new(),
            live_formula_chart: 1,
            live_formula_error: None,
            live_fft_id: None,
            live_fft_db: false,
            live_step_id: None,
            live_step_ref_id: None,
            live_step_target_text: String::new(),
            live_step_settle_pct: 0.02,
            theme: Choice::from_key(&get("xrdap.theme").unwrap_or_default()),
            mode: AppMode::Live,
            csv_viewer: CsvViewer::new(),
            last_csv_path: None,
        };
        let saved: Vec<SavedWatch> = get("xrdap.watches")
            .unwrap_or_default()
            .lines()
            .filter_map(SavedWatch::parse)
            .collect();
        if app.elf_path.trim().is_empty() {
            for w in saved {
                app.add_expr(&w.name, w.div, w.show, w.chart, true);
            }
        } else {
            // 按名字的监视项要等符号表
            app.restore = saved;
            app.load_elf();
        }
        app
    }

    pub(super) fn log(&mut self, msg: String) {
        let t = self.started.elapsed().as_secs_f64();
        self.log.push_back(format!("[{t:8.2}] {msg}"));
        while self.log.len() > LOG_LINES {
            self.log.pop_front();
        }
    }

    pub(super) fn send(&mut self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }

    /// 能不能读写、采样、控制内核：已连接探针与目标，且探针没有共享给外部工具。
    pub(super) fn usable(&self) -> bool {
        self.connected && self.target_connected && self.share.is_none()
    }

    fn on_frames(&mut self, frames: Vec<HostFrame>) {
        let idx: Vec<Option<usize>> = self
            .run_ids
            .iter()
            .map(|id| self.watches.iter().position(|w| w.id == *id))
            .collect();
        let mut csv_lost = false;
        let now = Instant::now();
        for f in &frames {
            let t0 = *self.t0_probe.get_or_insert(f.probe_us);
            let t = (f.probe_us as f64 - t0 as f64) / 1e6;
            self.t_last = Some(t);
            let record = self
                .csv
                .as_ref()
                .is_some_and(|c| f.host_unix_us >= c.start_unix_us);
            let mut cells = Vec::with_capacity(if record { f.values.len() } else { 0 });
            for (k, v) in f.values.iter().enumerate() {
                let Some(Some(i)) = idx.get(k) else {
                    if record {
                        cells.push(None);
                    }
                    continue;
                };
                let w = &mut self.watches[*i];
                if record {
                    cells.push(xrdap::csv::cell(&w.target.ty, v));
                }
                match v {
                    Some(Some(b)) => {
                        w.series.push(t, w.target.ty.to_f64(b));
                        w.failed = false;
                        if w.latest.as_ref() != Some(b) {
                            if w.latest.is_some() {
                                w.changed_at = Some(now);
                            }
                            w.latest = Some(b.clone());
                        }
                    }
                    Some(None) => w.failed = true,
                    None => {}
                }
            }
            let line = record.then(|| xrdap::csv::row(f, t, &cells));
            if let (Some(line), Some(c)) = (line, &mut self.csv) {
                if !c.push(line) {
                    csv_lost = true;
                    break;
                }
            }
        }
        if csv_lost {
            // 写文件的线程出错退出了，stop_csv 报告原因
            self.stop_csv();
        }
    }

    fn handle(&mut self, ev: Event) {
        match ev {
            Event::Connected { probe, target } => {
                self.connecting = false;
                self.connected = true;
                self.target_busy = false;
                self.probe_desc = probe;
                match target {
                    Ok(t) => {
                        self.target_connected = true;
                        self.target_desc = t;
                        self.target_error = None;
                        self.log(trf!(
                            "Connected: {}; {}",
                            "已连接：{}；{}",
                            self.probe_desc,
                            self.target_desc
                        ));
                    }
                    Err(err) => {
                        self.target_connected = false;
                        self.target_desc.clear();
                        self.target_error = Some(err.clone());
                        self.core = None;
                        self.core_info.clear();
                        self.core_busy = false;
                        self.log(trf!(
                            "Connected probe {} (target not connected: {err})",
                            "已连接探针 {}（未连接目标：{err}）",
                            self.probe_desc
                        ));
                    }
                }
            }
            Event::Target(res) => {
                self.target_busy = false;
                match res {
                    Ok(t) => {
                        self.target_connected = true;
                        self.target_desc = t;
                        self.target_error = None;
                        self.log(trf!(
                            "Target connected: {}",
                            "目标已连接：{}",
                            self.target_desc
                        ));
                    }
                    Err(err) => {
                        self.target_connected = false;
                        self.target_desc.clear();
                        self.target_error = Some(err.clone());
                        self.core = None;
                        self.core_info.clear();
                        self.core_busy = false;
                        self.log(trf!("Target not connected: {err}", "未连接目标：{err}"));
                    }
                }
            }
            Event::CoreInfo(text) => self.core_info = text,
            Event::Core { cmd, status } => self.on_core(cmd, status),
            Event::Sharing { attach, device } => {
                self.share_busy = false;
                self.sampling = false;
                self.log(trf!(
                    "Shared as USB DAP: {device}; attach: {attach}",
                    "已共享为 USB DAP：{device}；挂载：{attach}"
                ));
                self.share = Some(ShareState {
                    attach,
                    device,
                    client: None,
                });
            }
            Event::Share(ev) => {
                if let Some(st) = self.share.as_mut() {
                    st.client = match ev {
                        ShareEvent::Client(peer) => Some(peer),
                        ShareEvent::Idle(_) => None,
                    };
                }
            }
            Event::ShareStopped => {
                self.share_busy = false;
                self.share = None;
                self.log(tr("Sharing stopped", "已停止共享").into());
            }
            Event::WifiStatus(status) => {
                self.wifi_busy = false;
                self.wifi = Some(status);
            }
            Event::RadioPeers(res) => {
                self.radio_busy = false;
                if let Ok(ref data) = res {
                    for slot in &data.slots {
                        if let Some(dst) = self.radio_aliases.get_mut(usize::from(slot.slot)) {
                            *dst = slot.alias.clone();
                        }
                    }
                }
                self.radio = Some(res);
            }
            Event::RadioPaired { slot, link_id } => {
                self.log(match slot {
                    Some(s) => trf!(
                        "Pairing succeeded (slot [{s}], link_id=0x{link_id:08X})",
                        "配对成功（槽位 [{s}]，link_id=0x{link_id:08X}）"
                    ),
                    None => trf!(
                        "Pairing succeeded (link_id=0x{link_id:08X})",
                        "配对成功（link_id=0x{link_id:08X}）"
                    ),
                });
            }
            Event::WifiApplied { cleared } => {
                self.wifi_busy = false;
                self.log(if cleared {
                    tr(
                        "Wi-Fi credentials cleared; after restarting the probe no longer joins Wi-Fi",
                        "已清除热点参数，探针重启后不再连 Wi-Fi",
                    )
                    .into()
                } else {
                    trf!(
                        "Saved SSID {}; the probe joins it after restarting",
                        "已保存热点 {}，探针重启后连接",
                        self.wifi_ssid
                    )
                });
            }
            Event::Disconnected => {
                self.wifi = None;
                self.radio = None;
                self.radio_busy = false;
                self.radio_aliases = Default::default();
                self.flash_busy = false;
                self.flash_progress = None;
                self.core = None;
                self.core_info.clear();
                self.core_busy = false;
                self.connected = false;
                self.target_connected = false;
                self.target_busy = false;
                self.target_desc.clear();
                self.target_error = None;
                self.sampling = false;
                self.log(tr("Disconnected", "已断开").into());
            }
            Event::Failed { op, msg } => {
                match op {
                    Op::Connect => {
                        self.connecting = false;
                        self.connected = false;
                        self.target_connected = false;
                        self.target_busy = false;
                        self.target_error = None;
                    }
                    Op::Share => self.share_busy = false,
                    Op::Wifi => self.wifi_busy = false,
                    Op::Radio => self.radio_busy = false,
                    Op::Sample => self.starting = false,
                    Op::Read => {}
                }
                self.log(msg);
            }
            Event::ReadDone(tag, results) => self.on_read_done(tag, results),
            Event::WriteDone { name, ok, text } => self.on_write_done(name, ok, text),
            Event::Started { phases } => self.on_started(phases),
            Event::Frames(frames) => self.on_frames(frames),
            Event::Stats(s) => self.on_stats(s),
            Event::Stopped => self.on_stopped(),
            Event::FlashProgress(p) => {
                self.flash_progress = Some(p);
            }
            Event::FlashDone(res) => {
                self.flash_busy = false;
                self.flash_progress = None;
                match &res {
                    Ok(r) if r.verify_only => self.log(trf!(
                        "Verify-only PASS: {} ({} KiB), CRC32 0x{:08X}, {:.2}s",
                        "仅校验通过：{}（{} KiB），CRC32 0x{:08X}，耗时 {:.2}s",
                        r.chip,
                        r.flash_kb,
                        r.crc32_actual,
                        r.elapsed.as_secs_f32()
                    )),
                    Ok(r) => {
                        let skip_note = if r.sectors_skipped > 0 {
                            trf!(", {} skipped", "，跳过 {} 扇区", r.sectors_skipped)
                        } else {
                            String::new()
                        };
                        self.log(trf!(
                            "Flash & verify PASS: {} ({} KiB), {} bytes, {} sectors{}, CRC32 0x{:08X}, {:.2}s{}",
                            "烧录与校验通过：{}（{} KiB），写入 {} 字节，擦除 {} 扇区{}，CRC32 0x{:08X}，耗时 {:.2}s{}",
                            r.chip,
                            r.flash_kb,
                            r.bytes_written,
                            r.sectors_erased,
                            skip_note,
                            r.crc32_actual,
                            r.elapsed.as_secs_f32(),
                            if r.reset_done {
                                tr(", reset and running", "，已复位运行")
                            } else {
                                ""
                            }
                        ));
                    }
                    Err(e) => self.log(trf!("Flash failed: {e}", "烧录/校验失败：{e}")),
                }
                self.flash_result = Some(res);
            }
        }
    }

    fn on_core(&mut self, cmd: Option<CoreCmd>, status: Result<CoreStatus, String>) {
        if let Some(cmd) = cmd {
            self.core_busy = false;
            let what = match cmd {
                CoreCmd::Halt => tr("Halt", "停住"),
                CoreCmd::Resume => tr("Resume", "继续"),
                CoreCmd::Reset(AfterReset::Run) => tr("Reset", "复位"),
                CoreCmd::Reset(AfterReset::Halt) => tr("Reset and halt", "复位并停住"),
            };
            match &status {
                Ok(s) => self.log(trf!("{what}: core {}", "{what}：内核{}", s.state.text())),
                Err(e) => self.log(trf!("{what} failed: {e}", "{what}失败：{e}")),
            }
        }
        self.core = Some(status);
    }

    fn on_read_done(&mut self, tag: u64, results: Vec<ItemResult>) {
        let ids = self.read_ids.remove(&tag).unwrap_or_default();
        for (id, r) in ids.iter().zip(results) {
            if let Some(w) = self.watches.iter_mut().find(|w| w.id == *id) {
                if r.status == 0 {
                    w.latest = Some(r.value);
                    w.failed = false;
                } else {
                    w.failed = true;
                    w.note = xrdap::item_status_text(r.status, &w.target.chain);
                }
            }
        }
    }

    fn on_write_done(&mut self, name: String, ok: bool, text: String) {
        if let Some(w) = self.watches.iter_mut().find(|w| w.target.name == name) {
            w.note = if ok {
                text.clone()
            } else {
                trf!("Write failed: {text}", "写入失败：{text}")
            };
        }
        self.log(trf!(
            "Write {name}: {}",
            "写 {name}：{}",
            if ok {
                text
            } else {
                trf!("failed, {text}", "失败，{text}")
            }
        ));
    }

    fn on_started(&mut self, phases: Vec<(u16, u16)>) {
        self.starting = false;
        self.sampling = true;
        self.stats = Stats::default();
        self.rate = 0.0;
        self.rate_mark = None;
        self.t0_probe = None;
        self.t_last = None;
        for w in &mut self.watches {
            w.series.clear();
        }
        let spread = phases.iter().filter(|(d, _)| *d > 1).count();
        let extra = if spread > 0 {
            trf!(
                ", phases of {spread} divided items staggered",
                "，{spread} 个分频项已错开相位"
            )
        } else {
            String::new()
        };
        self.log(trf!(
            "Sampling started: {} variables{extra}",
            "开始采样：{} 个变量{extra}",
            self.run_ids.len()
        ));
    }

    fn on_stats(&mut self, s: Stats) {
        let now = Instant::now();
        match self.rate_mark {
            Some((t, n)) if now.duration_since(t) >= Duration::from_millis(900) => {
                self.rate = s.frames.saturating_sub(n) as f64 / now.duration_since(t).as_secs_f64();
                self.rate_mark = Some((now, s.frames));
            }
            None => self.rate_mark = Some((now, s.frames)),
            _ => {}
        }
        self.stats = s;
    }

    fn on_stopped(&mut self) {
        if self.sampling {
            let s = self.stats;
            self.log(trf!(
                "Sampling stopped: {} frames, dropped frames {}, skipped ticks {}, frame gaps {}, failed values {}",
                "停止采样：{} 帧，探针丢帧 {}，跳拍 {}，缺帧 {}，失败值 {}",
                s.frames, s.dropped, s.skipped, s.missing, s.failed_values
            ));
        }
        self.sampling = false;
        self.starting = false;
        self.stop_csv();
    }
}

impl App {
    /// 顶栏兼作标题栏：整条可以拖动窗口，标题和标签不响应点击；右侧是窗口按钮和主题选择。
    fn ui_bar(&mut self, ui: &mut egui::Ui) {
        // 整条顶栏（包括四周的内边距）都是拖动区
        let bar = ui.max_rect() + egui::Margin::symmetric(BAR_MARGIN_X, BAR_MARGIN_Y);
        window_frame::title_bar(ui, bar);
        ui.style_mut().interaction.selectable_labels = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                theme::path_label(ui, "XRDAP / HOST");
                ui.label(RichText::new("XR-DAP").text_style(egui::TextStyle::Heading));
            });
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(4.0);
            ui.selectable_value(&mut self.mode, AppMode::Live, tr("Live Debug", "实时调试"));
            ui.selectable_value(&mut self.mode, AppMode::Csv, tr("CSV Analysis", "CSV 分析"));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                window_frame::window_buttons(ui);
                ui.separator();
                for c in Choice::ALL.iter().rev() {
                    if ui.selectable_label(self.theme == *c, c.label()).clicked() {
                        self.theme = *c;
                        theme::choose(ui.ctx(), *c);
                    }
                }
                theme::path_label(ui, tr("Theme", "主题"));
            });
        });
    }
    pub(super) fn open_csv_in_viewer(&mut self, path: PathBuf) {
        self.csv_viewer.load_paths(&[path]);
        self.mode = AppMode::Csv;
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.rx.try_recv() {
            self.handle(ev);
        }
        self.poll_elf();
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .filter(|p| is_csv_file(p))
                .collect()
        });
        if !dropped.is_empty() {
            self.csv_viewer.load_paths(&dropped);
            self.mode = AppMode::Csv;
        }
        let p = theme::Palette::of(ctx.theme());
        // 导航栏兼标题栏：paper-raised 加底部一条 line
        egui::TopBottomPanel::top("bar")
            .frame(
                egui::Frame::new()
                    .fill(p.raised)
                    .inner_margin(egui::Margin::symmetric(BAR_MARGIN_X, BAR_MARGIN_Y)),
            )
            .show(ctx, |ui| self.ui_bar(ui));
        if self.mode == AppMode::Csv {
            self.csv_viewer.show(ctx);
        } else {
            // 页脚的位置放日志：paper-sunken 加顶部一条 line
            egui::TopBottomPanel::bottom("log")
                .resizable(true)
                .default_height(110.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.sunken)
                        .inner_margin(egui::Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical()
                        .stick_to_bottom(true)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            for l in &self.log {
                                ui.label(RichText::new(l).monospace().small());
                            }
                        });
                });
            if self.analysis_open {
                egui::TopBottomPanel::bottom("live_analysis")
                    .resizable(true)
                    .default_height(200.0)
                    .height_range(120.0..=400.0)
                    .frame(
                        egui::Frame::new()
                            .fill(p.raised)
                            .inner_margin(egui::Margin::symmetric(16, 8)),
                    )
                    .show(ctx, |ui| self.ui_live_analysis(ui));
            }
            egui::SidePanel::left("left")
                .resizable(true)
                .default_width(320.0)
                .width_range(260.0..=520.0)
                .show(ctx, |ui| {
                    // 屏幕矮时整栏滚动；高度够时变量列表占满剩下的空间
                    let h = ui.available_height();
                    egui::ScrollArea::vertical()
                        .id_salt("left")
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.left_view = (ui.min_rect().top(), h);
                            ui.add_space(8.0);
                            theme::card(ui, |ui| self.ui_connection(ui));
                            ui.add_space(8.0);
                            theme::card(ui, |ui| self.ui_elf(ui));
                            ui.add_space(8.0);
                            theme::card(ui, |ui| self.ui_flash(ui));
                            ui.add_space(8.0);
                            theme::card(ui, |ui| self.ui_vars(ui));
                        });
                });
            egui::CentralPanel::default().show(ctx, |ui| {
                self.ui_controls(ui);
                ui.separator();
                let h = (ui.available_height() * 0.38).max(80.0);
                ui.allocate_ui(egui::vec2(ui.available_width(), h), |ui| {
                    ui.set_max_height(h);
                    self.ui_watches(ui);
                });
                ui.separator();
                self.ui_plot(ui);
            });
            self.ui_tree(ctx);
            self.ui_csv_settings(ctx);
        }
        if self.sampling
            || self.starting
            || self.connecting
            || self.target_busy
            || self.radio_busy
            || self.flash_busy
        {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        // 连接期间每 0.5 秒读一次内核状态（读 DHCSR 是一次厂商 READ，采样期间也可以）
        if self.usable() && !self.core_busy {
            const POLL: Duration = Duration::from_millis(500);
            if self.last_core_poll.elapsed() >= POLL {
                self.last_core_poll = Instant::now();
                self.send(Cmd::PollCore);
            }
            ctx.request_repaint_after(POLL);
        }
        window_frame::edges(ctx);
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        // eframe 自己用 "window"、"egui" 这些键，这里的键都加 xrdap. 前缀
        storage.set_string("xrdap.theme", self.theme.key().into());
        storage.set_string("xrdap.probe", self.probe_spec.clone());
        storage.set_string("xrdap.serial_baud", self.baud.clone());
        storage.set_string("xrdap.clock", self.clock.clone());
        storage.set_string("xrdap.elf", self.elf_path.clone());
        storage.set_string("xrdap.period", self.period.clone());
        storage.set_string("xrdap.window", self.window_s.to_string());
        storage.set_string("xrdap.normalize", u8::from(self.plot.normalize).to_string());
        storage.set_string("xrdap.user_only", u8::from(self.user_only).to_string());
        storage.set_string("xrdap.csv_dir", self.csv_dir.clone());
        storage.set_string("xrdap.csv_prefix", self.csv_prefix.clone());
        storage.set_string("xrdap.csv_auto", u8::from(self.csv_auto).to_string());
        let watches: Vec<String> = self
            .watches
            .iter()
            .map(|w| SavedWatch::of(w).line())
            .collect();
        storage.set_string("xrdap.watches", watches.join("\n"));
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // 让后台线程停掉采样、断开探针。它可能正卡在打开探针里（串口最多等十几秒），
        // 窗口最多等 EXIT_WAIT，之后进程退出时线程随之结束
        const EXIT_WAIT: Duration = Duration::from_secs(3);
        self.send(Cmd::Disconnect);
        self.tx = None;
        let deadline = Instant::now() + EXIT_WAIT;
        if let Some(h) = self.worker.take() {
            while !h.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        self.stop_csv();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app() -> App {
        App::with_settings(egui::Context::default(), "127.0.0.1:0", |_| None)
    }

    fn wait_elf(a: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while a.elf_loading.is_some() && Instant::now() < deadline {
            a.poll_elf();
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(a.elf_loading.is_none(), "ELF 没有读完");
    }

    /// 一个操作失败只结束它自己的“进行中”状态，别的操作照常等结果。
    #[test]
    fn failure_ends_only_its_own_operation() {
        let mut a = app();
        (a.connected, a.wifi_busy, a.share_busy, a.starting) = (true, true, true, true);
        a.handle(Event::Failed {
            op: Op::Read,
            msg: "读取失败".into(),
        });
        assert!(a.connected && a.wifi_busy && a.share_busy && a.starting);
        a.handle(Event::Failed {
            op: Op::Wifi,
            msg: "配置 Wi-Fi 失败".into(),
        });
        assert!(!a.wifi_busy && a.share_busy && a.starting && a.connected);
    }

    /// ELF 在后台读；采样时不重新读，正在采样的监视项不会被换掉。
    #[test]
    fn elf_loads_in_background_and_not_while_sampling() {
        let mut a = app();
        a.elf_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../xrdap/tests/fixtures/types.elf"
        )
        .into();
        a.load_elf();
        wait_elf(&mut a);
        assert!(a.vars.iter().any(|v| v.name == "counter"));
        a.add_expr("counter", 1, true, 1, false);
        let ids: Vec<u64> = a.watches.iter().map(|w| w.id).collect();
        a.run_ids = ids.clone();
        a.sampling = true;
        a.load_elf();
        assert!(a.elf_loading.is_none());
        assert_eq!(a.watches.iter().map(|w| w.id).collect::<Vec<_>>(), ids);
    }

    /// 保存 Wi-Fi 时密码离开界面状态，失败也不留在界面里。
    #[test]
    fn wifi_password_leaves_gui_state() {
        let mut a = app();
        a.wifi_ssid = "lab".into();
        a.wifi_password = "12345678".into();
        let cmd = a.wifi_set_cmd();
        assert!(a.wifi_password.is_empty());
        assert!(matches!(
            cmd,
            Cmd::WifiApply(super::worker::WifiChange::Set { ref password, .. }) if password == "12345678"
        ));
        a.handle(Event::Failed {
            op: Op::Wifi,
            msg: "配置 Wi-Fi 失败".into(),
        });
        assert!(a.wifi_password.is_empty());
    }

    /// 启动时按名字的监视项等 ELF 读完再恢复。
    #[test]
    fn saved_watches_wait_for_symbols() {
        let mut a = App::with_settings(egui::Context::default(), "127.0.0.1:0", |k| match k {
            "xrdap.elf" => Some(
                concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../xrdap/tests/fixtures/types.elf"
                )
                .into(),
            ),
            "xrdap.watches" => Some("state.count	10	1	2".into()),
            _ => None,
        });
        assert!(a.watches.is_empty());
        wait_elf(&mut a);
        assert_eq!(a.watches.len(), 1);
        assert_eq!((a.watches[0].div, a.watches[0].chart), (10, 2));
    }

    #[test]
    fn probe_only_connection_and_target_transitions() {
        let mut a = app();
        a.handle(Event::Connected {
            probe: "USB XRobot".into(),
            target: Err("no answer".into()),
        });
        assert!(a.connected);
        assert!(!a.target_connected);
        assert!(!a.usable());
        assert_eq!(a.target_error.as_deref(), Some("no answer"));

        a.handle(Event::Target(Ok("DPIDR 0x2BA01477".into())));
        a.handle(Event::CoreInfo("Cortex-M4".into()));
        assert!(a.connected && a.target_connected && a.usable());
        assert!(a.target_error.is_none());
        assert_eq!(a.target_desc, "DPIDR 0x2BA01477");

        a.handle(Event::Target(Err("slot empty".into())));
        assert!(a.connected && !a.target_connected && !a.usable());
        assert!(a.core.is_none() && a.core_info.is_empty());
        assert_eq!(a.target_error.as_deref(), Some("slot empty"));
    }
}
