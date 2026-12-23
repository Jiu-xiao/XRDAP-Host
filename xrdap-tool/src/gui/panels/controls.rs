//! 中间上方：采样周期、开始停止、读一次、CSV 录制、曲线窗口和采样统计。

use std::path::{Path, PathBuf};

use eframe::egui::{self, RichText};
use xrdap::cortex::CoreState;
use xrdap::lang::tr;
use xrdap::trf;

use crate::gui::app::App;
use crate::gui::model::{local_timestamp_compact, sanitize_csv_prefix, unique_csv_path, Csv};
use crate::gui::theme;
use crate::gui::widgets::{fill_width, right_to_left_row, unix_us_now};
use crate::gui::worker::Cmd;

const WINDOWS: &[f64] = &[0.5, 1.0, 2.0, 5.0, 10.0, 30.0, 60.0, 120.0];

impl App {
    fn start(&mut self) {
        let period_us = match xrdap::watch::parse_period(&self.period) {
            Ok(p) => p,
            Err(e) => {
                self.log(trf!("Period: {e}", "周期：{e}"));
                return;
            }
        };
        if self.watches.is_empty() {
            self.log(tr("The watch table is empty", "监视表是空的").into());
            return;
        }
        self.run_ids = self.watches.iter().map(|w| w.id).collect();
        let targets = self.watches.iter().map(|w| w.target.clone()).collect();
        let divs = self.watches.iter().map(|w| w.div).collect();
        self.starting = true;
        let stop_on_full = self.stop_on_full;
        self.send(Cmd::Start {
            targets,
            divs,
            period_us,
            stop_on_full,
        });
    }

    fn read_once(&mut self) {
        if self.watches.is_empty() {
            return;
        }
        let tag = self.next_tag;
        self.next_tag += 1;
        self.read_ids
            .insert(tag, self.watches.iter().map(|w| w.id).collect());
        let targets = self.watches.iter().map(|w| w.target.clone()).collect();
        self.send(Cmd::Read(tag, targets));
    }

    fn csv_stem(&self) -> String {
        let prefix = sanitize_csv_prefix(&self.csv_prefix);
        format!("{prefix}_{}", local_timestamp_compact())
    }

    pub(crate) fn start_csv(&mut self) {
        let stem = self.csv_stem();
        let dir_str = self.csv_dir.trim();
        let requested_path: PathBuf = if !dir_str.is_empty() && self.csv_auto {
            unique_csv_path(Path::new(dir_str), &stem)
        } else {
            let mut d = rfd::FileDialog::new()
                .add_filter("CSV", &["csv"])
                .set_file_name(format!("{stem}.csv"));
            if !dir_str.is_empty() {
                let p = Path::new(dir_str);
                if p.is_dir() {
                    d = d.set_directory(p);
                }
            }
            let Some(path) = d.save_file() else {
                return;
            };
            path
        };
        let start_unix_us = unix_us_now();
        let line = xrdap::csv::header(
            self.run_ids
                .iter()
                .filter_map(|id| self.watches.iter().find(|w| w.id == *id))
                .map(|w| w.target.name.as_str()),
        );
        match Csv::start(&requested_path, line, start_unix_us) {
            Ok(csv) => {
                if csv.path != requested_path {
                    self.log(trf!(
                        "File exists; auto-renamed to {}",
                        "目标文件已存在，已自动改名为 {}",
                        csv.path.display()
                    ));
                }
                self.log(trf!("Recording to {}", "开始录制 {}", csv.path.display()));
                self.csv = Some(csv);
            }
            Err(e) => self.log(trf!(
                "Cannot create CSV {}: {e}",
                "创建 CSV {} 失败：{e}",
                requested_path.display()
            )),
        }
    }

    pub(crate) fn ui_csv_settings(&mut self, ctx: &egui::Context) {
        if !self.csv_settings_open {
            return;
        }
        let mut open = self.csv_settings_open;
        let fold = egui::Id::new("csv_settings_collapsed");
        let mut collapsed = ctx
            .data_mut(|d| d.get_persisted::<bool>(fold))
            .unwrap_or(false);
        egui::Window::new(tr("CSV settings", "CSV 录制设置"))
            .id(egui::Id::new("csv_settings"))
            .title_bar(false)
            .frame(theme::floating_frame(ctx))
            .default_width(440.0)
            .resizable(!collapsed)
            .show(ctx, |ui| {
                theme::floating_header(
                    ui,
                    "XRDAP / CSV",
                    tr("CSV recording", "CSV 录制设置"),
                    &mut collapsed,
                    &mut open,
                );
                if collapsed {
                    return;
                }
                ui.label(RichText::new(tr("Default folder", "默认保存目录")).small());
                right_to_left_row(ui, |ui| {
                    if ui.button(tr("Clear", "清空")).clicked() {
                        self.csv_dir.clear();
                    }
                    if ui
                        .button(tr("Browse…", "选择…"))
                        .on_hover_text(tr("Choose default CSV folder", "选择默认 CSV 保存目录"))
                        .clicked()
                    {
                        let mut d = rfd::FileDialog::new();
                        let cur = self.csv_dir.trim();
                        if !cur.is_empty() && Path::new(cur).is_dir() {
                            d = d.set_directory(cur);
                        }
                        if let Some(p) = d.pick_folder() {
                            self.csv_dir = p.display().to_string();
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.csv_dir)
                            .hint_text(tr("Empty: ask every time", "留空时每次弹窗选择"))
                            .desired_width(fill_width(ui)),
                    );
                });
                ui.horizontal(|ui| {
                    ui.label(tr("Filename prefix", "文件名前缀"));
                    ui.add(egui::TextEdit::singleline(&mut self.csv_prefix).desired_width(140.0));
                });
                ui.checkbox(
                    &mut self.csv_auto,
                    tr(
                        "Start recording directly into default folder (no dialog)",
                        "已设默认目录时直接开始录制（不弹窗）",
                    ),
                );
                let preview_dir = if self.csv_dir.trim().is_empty() {
                    Path::new(".")
                } else {
                    Path::new(self.csv_dir.trim())
                };
                let preview = unique_csv_path(preview_dir, &self.csv_stem());
                ui.label(
                    RichText::new(trf!(
                        "Next file (auto-renames on collision): {}",
                        "下一个文件（重名自动加 _2/_3）：{}",
                        preview.display()
                    ))
                    .weak()
                    .small(),
                );
                if let Some(last) = self.last_csv_path.clone() {
                    ui.add_space(4.0);
                    if ui
                        .button(tr(
                            "Open last recording in CSV Analysis",
                            "在 CSV 分析中打开上次录制",
                        ))
                        .on_hover_text(last.display().to_string())
                        .clicked()
                    {
                        open = false;
                        self.open_csv_in_viewer(last);
                    }
                }
            });
        ctx.data_mut(|d| d.insert_persisted(fold, collapsed));
        self.csv_settings_open = open;
    }

    pub(crate) fn stop_csv(&mut self) {
        if let Some(c) = self.csv.take() {
            let path = c.path.clone();
            match c.finish() {
                Ok(rows) => {
                    self.last_csv_path = Some(path.clone());
                    self.log(trf!(
                        "Recording ended: {}, {rows} rows",
                        "录制结束：{}，{rows} 行",
                        path.display()
                    ));
                }
                Err(e) => self.log(trf!(
                    "Writing {} failed: {e}",
                    "写 {} 失败：{e}",
                    path.display()
                )),
            }
        }
    }

    /// 现在不能开始采样的原因（按钮保持可点，点了说明原因）。
    fn why_not_start(&self) -> &'static str {
        if !self.connected {
            tr("No probe connected yet", "还没有连接探针")
        } else if self.share.is_some() {
            tr(
                "The probe is shared with another debug tool; stop sharing first",
                "探针正在共享给别的调试工具，先停止共享",
            )
        } else if !self.target_connected {
            tr(
                "No target connected; connect a target or select an online radio slot first",
                "未连接目标；请先连接目标或在无线配对中切换到在线槽位",
            )
        } else if self.elf_loading.is_some() {
            tr("The ELF is still loading", "ELF 还在读取")
        } else if self.flash_busy {
            tr("Flashing is in progress", "正在烧录中")
        } else if self.watches.is_empty() {
            tr(
                "The watch table is empty; add variables first",
                "监视表是空的，先添加变量",
            )
        } else {
            tr("Sampling is starting", "正在开始采样")
        }
    }

    pub(crate) fn ui_controls(&mut self, ui: &mut egui::Ui) {
        theme::path_label(ui, "XRDAP / WATCH");
        let mut start = false;
        let mut read = false;
        let mut csv_on = false;
        let mut csv_off = false;
        let mut clear = false;
        let mut send_csv = false;
        let mut open_last: Option<PathBuf> = None;
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Period", "周期"));
            ui.add_enabled(
                !self.sampling && !self.starting,
                egui::TextEdit::singleline(&mut self.period).desired_width(70.0),
            )
            .on_hover_text(tr("e.g. 1000 (µs), 500us, 2ms", "例如 1000（µs）、500us、2ms"));
            if self.sampling {
                if ui.button(tr("Stop sampling", "停止采样")).clicked() {
                    self.send(Cmd::Stop);
                }
            } else {
                // 读 ELF 期间监视表还没定下来
                let can = self.usable()
                    && !self.starting
                    && !self.flash_busy
                    && !self.watches.is_empty()
                    && self.elf_loading.is_none();
                // 连上探针以后，“开始采样”是窗口里唯一的主按钮；还不能开始时点了说明原因
                start = if self.usable() {
                    theme::primary_button(ui, tr("Start sampling", "开始采样")).clicked()
                } else {
                    ui.button(tr("Start sampling", "开始采样")).clicked()
                };
                if start && !can {
                    start = false;
                    self.log(self.why_not_start().into());
                }
            }
            if self.starting {
                ui.add(egui::Spinner::new());
            }
            ui.add_enabled_ui(!self.sampling, |ui| {
                ui.checkbox(
                    &mut self.stop_on_full,
                    tr("Drop new frames when full", "缓冲满时丢新帧"),
                )
                .on_hover_text(tr(
                    "By default the oldest frame is overwritten",
                    "默认覆盖最旧的帧",
                ));
            });
            read = ui
                .add_enabled(
                    self.usable() && !self.flash_busy,
                    egui::Button::new(tr("Read once", "读一次")),
                )
                .clicked();
            ui.separator();
            if let Some(c) = &self.csv {
                csv_off = ui.button(tr("Stop recording", "停止录制")).clicked();
                ui.label(trf!("Recording, {} rows", "录制中 {} 行", c.rows))
                    .on_hover_text(c.path.display().to_string());
            } else {
                let direct = !self.csv_dir.trim().is_empty() && self.csv_auto;
                let rec_label = if direct {
                    tr("Record CSV", "录制 CSV")
                } else {
                    tr("Record CSV…", "录制 CSV…")
                };
                let rec_tip = if direct {
                    trf!(
                        "Directly records to {} with timestamp and auto-rename on collision",
                        "直接录制到 {}，自动加时间戳并在重名时改名",
                        self.csv_dir.trim()
                    )
                } else {
                    tr(
                        "Choose where to save CSV (auto-renames if file already exists)",
                        "选择 CSV 保存位置（重名时自动加 _2/_3 防止覆盖）",
                    )
                    .into()
                };
                csv_on = ui
                    .add_enabled(self.sampling, egui::Button::new(rec_label))
                    .on_hover_text(rec_tip)
                    .clicked();
            }
            ui.toggle_value(
                &mut self.csv_settings_open,
                tr("CSV path", "CSV 路径"),
            )
            .on_hover_text(tr(
                "Set default CSV folder and filename prefix (auto-renames to prevent overwrite)",
                "设置 CSV 默认保存目录与文件名前缀（自动防重名改名）",
            ));
            if self.csv.is_none() {
                if let Some(last) = self.last_csv_path.clone() {
                    if ui
                        .button(tr("Open CSV Analysis", "在 CSV 分析中打开"))
                        .on_hover_text(last.display().to_string())
                        .clicked()
                    {
                        open_last = Some(last);
                    }
                }
            }
            let has_points = self.watches.iter().any(|w| w.series.has_points());
            if ui
                .add_enabled(
                    has_points,
                    egui::Button::new(tr("Send to CSV", "发到 CSV 分析")),
                )
                .on_hover_text(tr(
                    "Snapshot current watch curves directly into CSV Analysis (no disk file needed)",
                    "将当前实时曲线快照直接发送到 CSV 分析（零磁盘读写，含衍生曲线）",
                ))
                .clicked()
            {
                send_csv = true;
            }
            ui.separator();
            ui.label(tr("Window", "窗口"));
            egui::ComboBox::from_id_salt("window")
                .selected_text(format!("{} s", self.window_s))
                .width(70.0)
                .show_ui(ui, |ui| {
                    for &w in WINDOWS {
                        ui.selectable_value(&mut self.window_s, w, format!("{w} s"));
                    }
                });
            ui.toggle_value(&mut self.plot.normalize, tr("Normalize", "归一化"))
                .on_hover_text(tr(
                    "Scales each curve by its minimum and maximum in the window to the same height, to compare variables of very different magnitude",
                    "每条曲线按窗口里的最小、最大值缩放到同一高度，方便比较量级差很多的变量",
                ));
            ui.toggle_value(&mut self.paused, tr("Pause following", "暂停跟随"))
                .on_hover_text(tr(
                    "While paused the plot can be dragged and zoomed; data keeps arriving",
                    "暂停后可以拖动、缩放；数据照常接收",
                ));
            clear = ui.button(tr("Clear curves", "清空曲线")).clicked();
            ui.toggle_value(&mut self.plot.legend_open, tr("Legend", "图例"))
                .on_hover_text(tr(
                    "Floating curve legend: drag, fold and resize it, scroll through long lists",
                    "浮动的曲线图例：可拖动、折叠、调整大小，滚轮查看长列表",
                ));
            ui.toggle_value(&mut self.analysis_open, tr("Data Analysis", "数据分析"))
                .on_hover_text(tr(
                    "Toggle live stats table, FFT spectrum, and diff/math curves",
                    "展开/收起数据分析面板（统计表 / FFT 频谱 / 两线求差）",
                ));
        });
        if start {
            self.start();
        }
        if read {
            self.read_once();
        }
        if csv_on {
            self.start_csv();
        }
        if csv_off {
            self.stop_csv();
        }
        if clear {
            for w in &mut self.watches {
                w.series.clear();
            }
        }
        if send_csv {
            self.send_live_to_csv();
        }
        if let Some(last) = open_last {
            self.open_csv_in_viewer(last);
        }
        if self.sampling {
            let s = self.stats;
            let text = trf!(
                "{:.0} frames/s, {} frames, buffer {}/{} bytes; dropped frames {}, skipped ticks {}, frame gaps {}, failed values {}",
                "{:.0} 帧/s，共 {} 帧，缓冲 {}/{} 字节；探针丢帧 {}，跳拍 {}，缺帧 {}，失败值 {}",
                self.rate,
                s.frames,
                s.backlog,
                s.ring_bytes,
                s.dropped,
                s.skipped,
                s.missing,
                s.failed_values
            );
            ui.label(RichText::new(text).weak());
            // 跟不上是一个结论（协议文档 3.5 节），和建议一起出现
            if let Some(lag) = s.lag() {
                theme::fail(ui, lag.advice());
            }
            if let Some(Ok(c)) = &self.core {
                if matches!(c.state, CoreState::Halted | CoreState::Lockup) {
                    ui.label(
                        RichText::new(trf!(
                            "Target core {}, variables do not change",
                            "目标内核{}，变量不会变化",
                            c.state.text()
                        ))
                        .strong(),
                    );
                }
            }
        }
    }
}
