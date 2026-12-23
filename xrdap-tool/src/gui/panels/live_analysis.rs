//! 实时调试数据分析面板：统计表、FFT 频谱、阶跃响应、两线求差与公式表达式。

use eframe::egui::{
    self, Align2, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use xrdap::lang::tr;
use xrdap::trf;

use crate::gui::app::{App, AppMode};
use crate::gui::csv_viewer::analysis::{
    compute_fft_xy, compute_step_response, eval_formula, fmt_num, nice_ticks, AnalysisScope,
};
use crate::gui::csv_viewer::parser::{nearest_index, short_col_name, ColumnData, Dataset};
use crate::gui::model::{local_timestamp_compact, DerivedCurve, MathOp, KEEP_S, MAX_POINTS};
use crate::gui::plot::MAX_CHARTS;
use crate::gui::series::Series;
use crate::gui::theme::{self, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveAnalysisTab {
    Stats,
    Fft,
    Step,
    Diff,
}

impl App {
    /// 将 `[t0, t1]` 内的实时曲线（可选时间列与衍生曲线）打包为对齐的内存 `Dataset`。
    pub(crate) fn build_live_dataset(
        &self,
        t0: f64,
        t1: f64,
        include_t_col: bool,
        include_derived: bool,
        name: String,
    ) -> Option<Dataset> {
        let mut ts = Vec::new();
        for w in &self.watches {
            w.series.timestamps_in_range(t0, t1, &mut ts);
        }
        if ts.is_empty() {
            return None;
        }
        ts.sort_by(f64::total_cmp);
        ts.dedup_by(|a, b| (*a - *b).abs() <= 1e-9);
        let rows = ts.len();

        let mut base_cols = Vec::with_capacity(self.watches.len());
        for (i, w) in self.watches.iter().enumerate() {
            let mut values = Vec::with_capacity(rows);
            let mut valid_count = 0usize;
            for &t in &ts {
                let v = w.series.value_at(t).unwrap_or(f64::NAN);
                if v.is_finite() {
                    valid_count += 1;
                }
                values.push(v);
            }
            let full = w.target.name.clone();
            let short = short_col_name(&full);
            base_cols.push(ColumnData {
                index: i,
                name: full,
                short_name: short,
                values,
                valid_count,
                is_numeric: true,
            });
        }

        let base_ds = Dataset {
            id: 0,
            name: name.clone(),
            path: None,
            size: 0,
            rows,
            delim: ',',
            columns: base_cols,
            x_col: None,
            x_arr: ts.clone(),
            is_monotonic_x: true,
        };

        if !include_t_col && !include_derived {
            return Some(base_ds);
        }

        let mut columns = Vec::with_capacity(
            usize::from(include_t_col)
                + base_ds.columns.len()
                + if include_derived {
                    self.derived.len()
                } else {
                    0
                },
        );
        if include_t_col {
            columns.push(ColumnData {
                index: 0,
                name: "t".into(),
                short_name: "t".into(),
                values: ts.clone(),
                valid_count: rows,
                is_numeric: true,
            });
        }
        for mut col in base_ds.columns.clone() {
            col.index = columns.len();
            columns.push(col);
        }
        if include_derived {
            for d in &self.derived {
                let values = if let Some(expr) = &d.expr {
                    match eval_formula(expr, &base_ds) {
                        Ok(v) => v,
                        Err(_) => continue,
                    }
                } else {
                    let s = self.derived_series_in_range(d, t0, t1);
                    ts.iter()
                        .map(|&t| s.value_at(t).unwrap_or(f64::NAN))
                        .collect()
                };
                let valid_count = values.iter().filter(|v| v.is_finite()).count();
                let idx = columns.len();
                columns.push(ColumnData {
                    index: idx,
                    name: d.name.clone(),
                    short_name: d.name.clone(),
                    values,
                    valid_count,
                    is_numeric: true,
                });
            }
        }
        let est_size = rows * columns.len() * std::mem::size_of::<f64>();
        Some(Dataset {
            id: 0,
            name,
            path: None,
            size: est_size,
            rows,
            delim: ',',
            columns,
            x_col: include_t_col.then_some(0),
            x_arr: ts,
            is_monotonic_x: true,
        })
    }

    /// 零磁盘联动：把当前实时波形快照直接送到 CSV 分析视图并切换标签页。
    pub(crate) fn send_live_to_csv(&mut self) {
        let name = format!("live_{}", local_timestamp_compact());
        let Some(ds) = self.build_live_dataset(f64::NEG_INFINITY, f64::INFINITY, true, true, name)
        else {
            self.log(
                tr(
                    "No sampled points to send to CSV Analysis yet",
                    "当前暂无采样点可发送到 CSV 分析",
                )
                .into(),
            );
            return;
        };
        let rows = ds.rows;
        let cols = ds.columns.len().saturating_sub(1);
        self.csv_viewer.push_live_dataset(ds);
        self.mode = AppMode::Csv;
        self.log(trf!(
            "Sent {rows} rows × {cols} signal(s) to CSV Analysis",
            "已将实时快照（{rows} 行 × {cols} 曲线）发送到 CSV 分析"
        ));
    }

    /// 以当前可见的前两条监视曲线快速添加一条 `A - B` 差值曲线。
    pub(crate) fn add_quick_diff(&mut self) {
        let mut vis = self.watches.iter().filter(|w| w.show);
        let first = vis.next();
        let second = vis.next();
        let (a, b) = match (first, second) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                if self.watches.len() >= 2 {
                    (&self.watches[0], &self.watches[1])
                } else {
                    self.log(
                        tr(
                            "Need at least 2 watch variables to compute difference",
                            "至少需要 2 个监视变量才能两线求差",
                        )
                        .into(),
                    );
                    return;
                }
            }
        };
        let (a_id, b_id, chart) = (a.id, b.id, a.chart);
        self.add_derived_curve(a_id, b_id, MathOp::Sub, chart);
        self.analysis_open = true;
    }

    pub(crate) fn add_derived_curve(&mut self, a_id: u64, b_id: u64, op: MathOp, chart: u8) {
        let (Some(a), Some(b)) = (
            self.watches.iter().find(|w| w.id == a_id),
            self.watches.iter().find(|w| w.id == b_id),
        ) else {
            return;
        };
        let name = op.label(&a.target.name, &b.target.name);
        let id = self.next_id;
        self.next_id += 1;
        let channel = id as usize;
        self.derived.push(DerivedCurve {
            id,
            name: name.clone(),
            a_id,
            b_id,
            op,
            expr: None,
            chart: chart.clamp(1, MAX_CHARTS),
            show: true,
            channel,
        });
        self.log(trf!(
            "Added derived curve: {name}",
            "已添加衍生曲线：{name}"
        ));
    }

    pub(crate) fn add_live_formula(&mut self) {
        if self.watches.is_empty() {
            self.live_formula_error =
                Some(tr("Add watch variables first", "请先添加监视变量").into());
            return;
        }
        let expr = self.live_formula_expr.trim().to_string();
        if expr.is_empty() {
            self.live_formula_error = Some(tr("Enter an expression", "请输入公式表达式").into());
            return;
        }
        // 在不含数据点时用 1 行零值快照做语法/变量名校验
        let probe_ds = self
            .build_live_dataset(
                f64::NEG_INFINITY,
                f64::INFINITY,
                false,
                false,
                "live".into(),
            )
            .unwrap_or_else(|| {
                let columns = self
                    .watches
                    .iter()
                    .enumerate()
                    .map(|(i, w)| {
                        let full = w.target.name.clone();
                        ColumnData {
                            index: i,
                            short_name: short_col_name(&full),
                            name: full,
                            values: vec![0.0],
                            valid_count: 1,
                            is_numeric: true,
                        }
                    })
                    .collect();
                Dataset {
                    id: 0,
                    name: "live".into(),
                    path: None,
                    size: 0,
                    rows: 1,
                    delim: ',',
                    columns,
                    x_col: None,
                    x_arr: vec![0.0],
                    is_monotonic_x: true,
                }
            });
        if let Err(e) = eval_formula(&expr, &probe_ds) {
            self.live_formula_error = Some(e);
            return;
        }
        let name = if self.live_formula_name.trim().is_empty() {
            expr.clone()
        } else {
            self.live_formula_name.trim().to_string()
        };
        let id = self.next_id;
        self.next_id += 1;
        let channel = id as usize;
        self.derived.push(DerivedCurve {
            id,
            name: name.clone(),
            a_id: 0,
            b_id: 0,
            op: MathOp::Sub,
            expr: Some(expr),
            chart: self.live_formula_chart.clamp(1, MAX_CHARTS),
            show: true,
            channel,
        });
        self.live_formula_error = None;
        self.live_formula_name.clear();
        self.log(trf!(
            "Added formula curve: {name}",
            "已添加实时公式曲线：{name}"
        ));
    }

    pub(crate) fn derived_series_in_range(&self, d: &DerivedCurve, x0: f64, x1: f64) -> Series {
        if let Some(expr) = &d.expr {
            let mut out = Series::new(KEEP_S, MAX_POINTS);
            if let Some(ds) = self.build_live_dataset(x0, x1, false, false, "live".into()) {
                if let Ok(vals) = eval_formula(expr, &ds) {
                    for (t, v) in ds.x_arr.into_iter().zip(vals) {
                        if t.is_finite() && v.is_finite() {
                            out.push(t, v);
                        }
                    }
                }
            }
            return out;
        }
        let (Some(a), Some(b)) = (
            self.watches.iter().find(|w| w.id == d.a_id),
            self.watches.iter().find(|w| w.id == d.b_id),
        ) else {
            return Series::new(KEEP_S, MAX_POINTS);
        };
        Series::derive_in_range(&a.series, &b.series, d.op, x0, x1, KEEP_S, MAX_POINTS)
    }

    pub(crate) fn prune_derived_for(&mut self, watch_id: u64) {
        self.derived
            .retain(|d| d.expr.is_some() || (d.a_id != watch_id && d.b_id != watch_id));
        if self.diff_a_id == Some(watch_id) {
            self.diff_a_id = self.watches.first().map(|w| w.id);
        }
        if self.diff_b_id == Some(watch_id) {
            self.diff_b_id = self.watches.get(1).or(self.watches.first()).map(|w| w.id);
        }
        if self.live_fft_id == Some(watch_id) {
            self.live_fft_id = None;
        }
        if self.live_step_id == Some(watch_id) {
            self.live_step_id = None;
        }
        if self.live_step_ref_id == Some(watch_id) {
            self.live_step_ref_id = None;
        }
    }

    fn live_active_range(&self) -> Result<(f64, f64), &'static str> {
        match self.live_analysis_scope {
            AnalysisScope::Window => Ok(self.plot.last_bounds),
            AnalysisScope::Cursors => match (self.plot.cursor_a, self.plot.cursor_b) {
                (Some(a), Some(b)) if (b - a).abs() > 1e-12 => Ok((a.min(b), a.max(b))),
                _ => Err(tr(
                    "Set both A and B cursors first (click for A, Shift+click for B)",
                    "请先在曲线上放置 A、B 两个游标（单击放 A，Shift+单击放 B）",
                )),
            },
        }
    }

    pub(crate) fn ui_live_analysis(&mut self, ui: &mut egui::Ui) {
        let range = self.live_active_range();
        ui.horizontal_wrapped(|ui| {
            theme::path_label(ui, "XRDAP / ANALYSIS");
            ui.separator();
            for (tab, label) in [
                (LiveAnalysisTab::Stats, tr("Stats", "统计表")),
                (LiveAnalysisTab::Fft, tr("FFT Spectrum", "FFT 频谱")),
                (LiveAnalysisTab::Step, tr("Step Response", "阶跃响应")),
                (LiveAnalysisTab::Diff, tr("Diff / Math", "两线求差")),
            ] {
                ui.selectable_value(&mut self.analysis_tab, tab, label);
            }
            if matches!(
                self.analysis_tab,
                LiveAnalysisTab::Stats | LiveAnalysisTab::Fft | LiveAnalysisTab::Step
            ) {
                ui.separator();
                ui.selectable_value(
                    &mut self.live_analysis_scope,
                    AnalysisScope::Window,
                    tr("Window", "当前窗口"),
                );
                ui.selectable_value(
                    &mut self.live_analysis_scope,
                    AnalysisScope::Cursors,
                    tr("A–B Cursors", "A–B 游标"),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    self.analysis_open = false;
                }
                let (rx0, rx1, prefix) = match (self.live_analysis_scope, range) {
                    (AnalysisScope::Cursors, Ok((a, b))) => (a, b, "A–B"),
                    _ => {
                        let (a, b) = self.plot.last_bounds;
                        (a, b, "t")
                    }
                };
                ui.label(
                    RichText::new(format!(
                        "{prefix}: [{rx0:.3} .. {rx1:.3}] s  Δ={:.3} s",
                        (rx1 - rx0).max(0.0)
                    ))
                    .monospace()
                    .weak()
                    .small(),
                );
            });
        });
        ui.separator();
        match self.analysis_tab {
            LiveAnalysisTab::Stats => self.ui_live_stats(ui, range),
            LiveAnalysisTab::Fft => self.ui_live_fft(ui, range),
            LiveAnalysisTab::Step => self.ui_live_step(ui, range),
            LiveAnalysisTab::Diff => self.ui_live_diff(ui),
        }
    }

    fn ui_live_stats(&self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        let p = Palette::current(ui);
        let mut any = false;
        egui::ScrollArea::both()
            .id_salt("live_stats_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("live_stats_grid")
                    .striped(true)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        for h in [
                            tr("Signal", "曲线"),
                            tr("Count", "点数"),
                            "Min",
                            "Max",
                            "Pk-Pk",
                            tr("Mean", "均值"),
                            tr("Std", "标准差"),
                            "RMS",
                            tr("First", "首值"),
                            tr("Last", "末值"),
                            "Δ",
                        ] {
                            ui.label(RichText::new(h).strong().small());
                        }
                        ui.end_row();
                        for w in self.watches.iter().filter(|w| w.show) {
                            if let Some(st) = w.series.stats_in_range(x0, x1) {
                                any = true;
                                ui.label(
                                    RichText::new(&w.target.name)
                                        .small()
                                        .color(p.channel(w.channel)),
                                );
                                ui.label(RichText::new(st.count.to_string()).monospace().small());
                                ui.label(RichText::new(fmt_num(st.min, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.max, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.pk_pk(), 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.mean, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.std, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.rms, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.first, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.last, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.delta(), 5)).monospace().small());
                                ui.end_row();
                            }
                        }
                        for d in self.derived.iter().filter(|d| d.show) {
                            let s = self.derived_series_in_range(d, x0, x1);
                            if let Some(st) = s.stats_in_range(x0, x1) {
                                any = true;
                                ui.label(
                                    RichText::new(&d.name).small().color(p.channel(d.channel)),
                                );
                                ui.label(RichText::new(st.count.to_string()).monospace().small());
                                ui.label(RichText::new(fmt_num(st.min, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.max, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.pk_pk(), 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.mean, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.std, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.rms, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.first, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.last, 5)).monospace().small());
                                ui.label(RichText::new(fmt_num(st.delta(), 5)).monospace().small());
                                ui.end_row();
                            }
                        }
                    });
                if !any {
                    ui.label(
                        RichText::new(tr(
                            "No samples in the current window yet",
                            "当前时间窗口内暂无采样数据",
                        ))
                        .weak()
                        .small(),
                    );
                }
            });
    }

    fn ui_live_fft(&mut self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        let p = *Palette::current(ui);
        let options: Vec<(u64, String, usize)> = self
            .watches
            .iter()
            .map(|w| (w.id, w.target.name.clone(), w.channel))
            .chain(
                self.derived
                    .iter()
                    .map(|d| (d.id, d.name.clone(), d.channel)),
            )
            .collect();
        if options.is_empty() {
            ui.label(
                RichText::new(tr("Add watch variables first", "请先添加监视变量"))
                    .weak()
                    .small(),
            );
            return;
        }
        if self
            .live_fft_id
            .is_none_or(|id| !options.iter().any(|(oid, _, _)| *oid == id))
        {
            self.live_fft_id = self
                .watches
                .iter()
                .find(|w| w.show)
                .map(|w| w.id)
                .or_else(|| options.first().map(|(id, _, _)| *id));
        }
        let mut selected = self.live_fft_id;
        ui.horizontal(|ui| {
            let cur_name = selected
                .and_then(|id| options.iter().find(|(oid, _, _)| *oid == id))
                .map_or("-", |(_, name, _)| name.as_str());
            egui::ComboBox::from_id_salt("live_fft_curve")
                .selected_text(truncate_chars(cur_name, 28))
                .width(220.0)
                .show_ui(ui, |ui| {
                    for (id, name, _) in &options {
                        ui.selectable_value(&mut selected, Some(*id), name);
                    }
                });
            ui.selectable_value(&mut self.live_fft_db, false, tr("Linear", "线性幅值"));
            ui.selectable_value(&mut self.live_fft_db, true, "dB");
        });
        self.live_fft_id = selected;
        let Some(id) = selected else {
            return;
        };
        let (xs, ys, color) = if let Some(w) = self.watches.iter().find(|w| w.id == id) {
            let (xs, ys) = w.series.slice_xy(x0, x1);
            (xs, ys, p.channel(w.channel))
        } else if let Some(d) = self.derived.iter().find(|d| d.id == id) {
            let s = self.derived_series_in_range(d, x0, x1);
            let (xs, ys) = s.slice_xy(x0, x1);
            (xs, ys, p.channel(d.channel))
        } else {
            return;
        };
        let fft = match compute_fft_xy(&xs, &ys) {
            Ok(f) => f,
            Err(e) => {
                theme::fail(ui, e);
                return;
            }
        };
        ui.label(
            RichText::new(format!(
                "N={} · fs≈{} Hz · Δf={} Hz · Peak: {} Hz ({})",
                fft.n,
                fmt_num(fft.fs_est, 4),
                fmt_num(fft.freq_res, 4),
                fmt_num(fft.peak_freq, 5),
                if self.live_fft_db {
                    format!("{:.1} dB", 20.0 * fft.peak_amp.max(1e-12).log10())
                } else {
                    fmt_num(fft.peak_amp, 4)
                }
            ))
            .monospace()
            .small(),
        );
        let avail = ui.available_size();
        let (rect, resp) =
            ui.allocate_exact_size(Vec2::new(avail.x, avail.y.max(64.0)), Sense::hover());
        let inner = Rect::from_min_max(
            Pos2::new(rect.left() + 62.0, rect.top() + 8.0),
            Pos2::new(rect.right() - 12.0, rect.bottom() - 20.0),
        );
        if inner.width() < 20.0 || inner.height() < 16.0 || fft.freqs.is_empty() {
            return;
        }
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::ZERO, p.sunken);
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.line),
            StrokeKind::Inside,
        );
        let vals: Vec<f64> = if self.live_fft_db {
            fft.amps
                .iter()
                .map(|&a| 20.0 * a.max(1e-12).log10())
                .collect()
        } else {
            fft.amps.clone()
        };
        let (mut y0, mut y1) = (f64::INFINITY, f64::NEG_INFINITY);
        for &v in &vals {
            if v.is_finite() {
                y0 = y0.min(v);
                y1 = y1.max(v);
            }
        }
        if !self.live_fft_db {
            y0 = 0.0;
        }
        let pad = if (y1 - y0).abs() < 1e-12 {
            1.0
        } else {
            (y1 - y0) * 0.08
        };
        let (y0, y1) = (y0 - if self.live_fft_db { pad } else { 0.0 }, y1 + pad);
        let to_px = |v: f64, a: f64, b: f64, p0: f32, p1: f32| {
            p0 + ((v - a) / (b - a).max(1e-12)) as f32 * (p1 - p0)
        };
        for f in nice_ticks(
            0.0,
            fft.f_max,
            ((inner.width() / 90.0).floor() as usize).clamp(2, 8),
        ) {
            let px = to_px(f, 0.0, fft.f_max, inner.left(), inner.right());
            painter.line_segment(
                [Pos2::new(px, inner.top()), Pos2::new(px, inner.bottom())],
                Stroke::new(1.0_f32, p.line),
            );
            painter.text(
                Pos2::new(px, inner.bottom() + 4.0),
                Align2::CENTER_TOP,
                fmt_num(f, 4),
                FontId::monospace(10.0),
                p.ink_muted,
            );
        }
        for y in nice_ticks(y0, y1, 4) {
            let py = to_px(y, y0, y1, inner.bottom(), inner.top());
            painter.line_segment(
                [Pos2::new(inner.left(), py), Pos2::new(inner.right(), py)],
                Stroke::new(1.0_f32, p.line),
            );
            painter.text(
                Pos2::new(inner.left() - 6.0, py),
                Align2::RIGHT_CENTER,
                fmt_num(y, 4),
                FontId::monospace(10.0),
                p.ink_muted,
            );
        }
        let clipped = painter.with_clip_rect(inner);
        let width_px = inner.width().max(1.0) as usize;
        let step = (fft.freqs.len() / width_px).max(1);
        let mut pts = Vec::new();
        let mut i = 0usize;
        while i < fft.freqs.len() {
            let end = (i + step).min(fft.freqs.len());
            let mut bi = i;
            let mut bv = f64::NEG_INFINITY;
            for (k, &v) in vals[i..end].iter().enumerate() {
                if v > bv {
                    bv = v;
                    bi = i + k;
                }
            }
            pts.push(Pos2::new(
                to_px(fft.freqs[bi], 0.0, fft.f_max, inner.left(), inner.right()),
                to_px(vals[bi], y0, y1, inner.bottom(), inner.top()),
            ));
            i = end;
        }
        clipped.add(egui::Shape::line(pts, Stroke::new(1.5_f32, color)));
        let pk_x = to_px(fft.peak_freq, 0.0, fft.f_max, inner.left(), inner.right());
        clipped.line_segment(
            [
                Pos2::new(pk_x, inner.top()),
                Pos2::new(pk_x, inner.bottom()),
            ],
            Stroke::new(1.0_f32, p.ink),
        );
        let hovering = resp.hover_pos().filter(|pos| inner.contains(*pos));
        if hovering.is_none() {
            let (lbl_x, align) = if pk_x + 24.0 > inner.right() {
                (pk_x - 3.0, Align2::RIGHT_TOP)
            } else {
                (pk_x + 3.0, Align2::LEFT_TOP)
            };
            clipped.text(
                Pos2::new(lbl_x, inner.top() + 2.0),
                align,
                "PK",
                FontId::monospace(10.0),
                p.ink,
            );
        }
        if let Some(pos) = hovering {
            let f_val = ((pos.x - inner.left()) / inner.width()).clamp(0.0, 1.0) as f64 * fft.f_max;
            if let Some(idx) = nearest_index(&fft.freqs, true, f_val) {
                let unit = if self.live_fft_db { " dB" } else { "" };
                painter.text(
                    Pos2::new(inner.right() - 6.0, inner.top() + 4.0),
                    Align2::RIGHT_TOP,
                    format!(
                        "{} Hz : {}{unit}",
                        fmt_num(fft.freqs[idx], 5),
                        fmt_num(vals[idx], 4)
                    ),
                    FontId::monospace(10.5),
                    p.ink,
                );
            }
        }
    }

    fn ui_live_step(&mut self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        let options: Vec<(u64, String)> = self
            .watches
            .iter()
            .map(|w| (w.id, w.target.name.clone()))
            .chain(self.derived.iter().map(|d| (d.id, d.name.clone())))
            .collect();
        if options.is_empty() {
            ui.label(
                RichText::new(tr("Add watch variables first", "请先添加监视变量"))
                    .weak()
                    .small(),
            );
            return;
        }
        if self
            .live_step_id
            .is_none_or(|id| !options.iter().any(|(oid, _)| *oid == id))
        {
            self.live_step_id = self
                .watches
                .iter()
                .find(|w| w.show)
                .map(|w| w.id)
                .or_else(|| options.first().map(|(id, _)| *id));
        }
        if self
            .live_step_ref_id
            .is_some_and(|id| !options.iter().any(|(oid, _)| *oid == id))
        {
            self.live_step_ref_id = None;
        }
        let mut sel = self.live_step_id;
        let mut ref_sel = self.live_step_ref_id;
        ui.horizontal_wrapped(|ui| {
            let cur_name = sel
                .and_then(|id| options.iter().find(|(oid, _)| *oid == id))
                .map_or("-", |(_, name)| name.as_str());
            ui.label(RichText::new(tr("Signal", "曲线")).small());
            egui::ComboBox::from_id_salt("live_step_curve")
                .selected_text(truncate_chars(cur_name, 26))
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (id, name) in &options {
                        ui.selectable_value(&mut sel, Some(*id), name);
                    }
                });
            ui.separator();
            let ref_name = ref_sel
                .and_then(|id| options.iter().find(|(oid, _)| *oid == id))
                .map_or(tr("None", "无"), |(_, name)| name.as_str());
            ui.label(RichText::new(tr("Ref curve", "参考曲线")).small());
            egui::ComboBox::from_id_salt("live_step_ref")
                .selected_text(truncate_chars(ref_name, 22))
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut ref_sel, None, tr("None", "无"));
                    for (id, name) in &options {
                        ui.selectable_value(&mut ref_sel, Some(*id), name);
                    }
                });
            ui.label(RichText::new(tr("Target", "目标值")).small());
            ui.add(
                egui::TextEdit::singleline(&mut self.live_step_target_text)
                    .hint_text(tr("optional", "可选"))
                    .desired_width(72.0),
            );
            ui.separator();
            ui.selectable_value(&mut self.live_step_settle_pct, 0.02, "±2%");
            ui.selectable_value(&mut self.live_step_settle_pct, 0.05, "±5%");
        });
        self.live_step_id = sel;
        self.live_step_ref_id = ref_sel;

        let Some(id) = sel else {
            return;
        };
        let (xs, ys) = if let Some(w) = self.watches.iter().find(|w| w.id == id) {
            w.series.slice_xy(x0, x1)
        } else if let Some(d) = self.derived.iter().find(|d| d.id == id) {
            self.derived_series_in_range(d, x0, x1).slice_xy(x0, x1)
        } else {
            return;
        };

        let target_opt = if !self.live_step_target_text.trim().is_empty() {
            match self.live_step_target_text.trim().parse::<f64>() {
                Ok(v) if v.is_finite() => Some(v),
                _ => {
                    theme::fail(
                        ui,
                        tr(
                            "Invalid target value (enter a number)",
                            "目标值格式无效（请输入数字）",
                        ),
                    );
                    return;
                }
            }
        } else if let Some(rid) = ref_sel {
            if let Some(rw) = self.watches.iter().find(|w| w.id == rid) {
                rw.series.stats_in_range(x0, x1).map(|st| st.last)
            } else {
                self.derived
                    .iter()
                    .find(|d| d.id == rid)
                    .and_then(|rd| {
                        self.derived_series_in_range(rd, x0, x1)
                            .stats_in_range(x0, x1)
                    })
                    .map(|st| st.last)
            }
        } else {
            None
        };

        let res = match compute_step_response(&xs, &ys, target_opt, self.live_step_settle_pct) {
            Ok(r) => r,
            Err(e) => {
                theme::fail(ui, e);
                return;
            }
        };
        let p = Palette::current(ui);
        let fmt_opt_t =
            |v: Option<f64>| v.map_or_else(|| "—".to_string(), |t| format!("{} s", fmt_num(t, 5)));
        let settle_lbl = format!(
            "{} (±{:.0}%)",
            tr("Settle time", "调节时间"),
            res.settle_pct * 100.0
        );
        let rows: Vec<(&str, String)> = vec![
            (tr("Initial (y0)", "初值 (y0)"), fmt_num(res.y0, 5)),
            (tr("Steady (y_ss)", "终值 (y_ss)"), fmt_num(res.y_ss, 5)),
            (tr("Step (Δy)", "阶跃幅值 (Δy)"), fmt_num(res.step, 5)),
            (
                tr("Rise time (10%→90%)", "上升时间 (10%→90%)"),
                fmt_opt_t(res.rise_time),
            ),
            (tr("Peak", "峰值"), fmt_num(res.peak_val, 5)),
            (
                tr("Peak time (Δtp)", "峰值时间 (Δtp)"),
                format!("{} s", fmt_num(res.peak_time_rel(), 5)),
            ),
            (
                tr("Overshoot", "超调量"),
                format!("{:.2} %", res.overshoot_pct),
            ),
            (
                &settle_lbl,
                res.settle_time.map_or_else(
                    || tr("Unsettled", "未稳定").into(),
                    |t| format!("{} s", fmt_num(t, 5)),
                ),
            ),
            (
                tr("Steady error", "稳态误差"),
                match (res.steady_err, res.target) {
                    (Some(e), Some(tgt)) => format!("{} (ref {})", fmt_num(e, 5), fmt_num(tgt, 5)),
                    _ => "—".into(),
                },
            ),
        ];
        egui::ScrollArea::vertical()
            .id_salt("live_step_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("live_step_grid")
                    .striped(true)
                    .spacing([24.0, 6.0])
                    .show(ui, |ui| {
                        for chunk in rows.chunks(3) {
                            for (k, v) in chunk {
                                ui.vertical(|ui| {
                                    ui.label(RichText::new(*k).weak().small());
                                    ui.label(RichText::new(v).monospace().strong().color(p.ink));
                                });
                            }
                            ui.end_row();
                        }
                    });
                ui.add_space(4.0);
                ui.label(
                    RichText::new(format!(
                        "{} {} · [{:.3} .. {:.3}] s (Δ={:.3} s)",
                        tr("Samples:", "有效点数:"),
                        res.count,
                        res.t_start,
                        res.t_end,
                        (res.t_end - res.t_start).max(0.0)
                    ))
                    .monospace()
                    .weak()
                    .small(),
                );
            });
    }

    fn ui_live_diff(&mut self, ui: &mut egui::Ui) {
        let p = *Palette::current(ui);
        if self.watches.is_empty() {
            ui.label(
                RichText::new(tr(
                    "Add watch variables first to create difference or formula curves",
                    "请先添加监视变量后再创建两线求差或公式曲线",
                ))
                .weak()
                .small(),
            );
            return;
        }
        // 快捷两线求差构建器（至少 2 个变量时可用）
        if self.watches.len() >= 2 {
            if self
                .diff_a_id
                .is_none_or(|id| !self.watches.iter().any(|w| w.id == id))
            {
                self.diff_a_id = Some(self.watches[0].id);
            }
            if self
                .diff_b_id
                .is_none_or(|id| !self.watches.iter().any(|w| w.id == id))
            {
                self.diff_b_id = Some(self.watches[1].id);
            }
            let mut add_req = None;
            let mut quick = false;
            ui.horizontal_wrapped(|ui| {
                let name_of = |id: Option<u64>, watches: &[crate::gui::model::Watch]| {
                    id.and_then(|x| watches.iter().find(|w| w.id == x))
                        .map_or("-", |w| w.target.name.as_str())
                        .to_string()
                };
                let a_name = name_of(self.diff_a_id, &self.watches);
                egui::ComboBox::from_id_salt("live_diff_a")
                    .selected_text(truncate_chars(&a_name, 24))
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for w in &self.watches {
                            ui.selectable_value(&mut self.diff_a_id, Some(w.id), &w.target.name);
                        }
                    });
                egui::ComboBox::from_id_salt("live_diff_op")
                    .selected_text(self.diff_op.symbol())
                    .width(74.0)
                    .show_ui(ui, |ui| {
                        for op in MathOp::ALL {
                            ui.selectable_value(&mut self.diff_op, op, op.symbol());
                        }
                    });
                let b_name = name_of(self.diff_b_id, &self.watches);
                egui::ComboBox::from_id_salt("live_diff_b")
                    .selected_text(truncate_chars(&b_name, 24))
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        for w in &self.watches {
                            ui.selectable_value(&mut self.diff_b_id, Some(w.id), &w.target.name);
                        }
                    });
                ui.label(tr("Chart", "图"));
                ui.add(
                    egui::DragValue::new(&mut self.diff_chart)
                        .range(1..=MAX_CHARTS)
                        .speed(0.05),
                );
                if ui.button(tr("Add", "添加")).clicked() {
                    if let (Some(a), Some(b)) = (self.diff_a_id, self.diff_b_id) {
                        add_req = Some((a, b, self.diff_op, self.diff_chart));
                    }
                }
                if ui
                    .button(tr("Quick Δ (1st two)", "前两可见线求差"))
                    .clicked()
                {
                    quick = true;
                }
            });
            if let Some((a, b, op, chart)) = add_req {
                self.add_derived_curve(a, b, op, chart);
            }
            if quick {
                self.add_quick_diff();
            }
        }
        // 通用实时公式输入（支持 c0/c1/变量名、单位换算与 deriv/sma/ema/abs 等函数）
        let mut add_formula = false;
        let formula_tip = {
            let vars: Vec<String> = self
                .watches
                .iter()
                .take(8)
                .enumerate()
                .map(|(i, w)| format!("c{i}={}", short_col_name(&w.target.name)))
                .collect();
            format!(
                "{}\n支持 + - * / ^ ()、pi/e/x/i、变量短名，以及 abs/sqrt/sin/cos/tan/log/exp/min/max/clamp/diff/deriv/sma/ema",
                vars.join(", ")
            )
        };
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new(tr("Formula", "公式")).small());
            ui.add(
                egui::TextEdit::singleline(&mut self.live_formula_name)
                    .hint_text(tr("Name (optional)", "名称（可选）"))
                    .desired_width(110.0),
            );
            let resp = ui
                .add(
                    egui::TextEdit::singleline(&mut self.live_formula_expr)
                        .hint_text("c0 * 0.1047, abs(c0 - c1), sma(c0, 5)")
                        .desired_width(240.0),
                )
                .on_hover_text(&formula_tip);
            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                add_formula = true;
            }
            ui.label(tr("Chart", "图"));
            ui.add(
                egui::DragValue::new(&mut self.live_formula_chart)
                    .range(1..=MAX_CHARTS)
                    .speed(0.05),
            );
            if ui
                .button(tr("Add formula", "添加公式"))
                .on_hover_text(&formula_tip)
                .clicked()
            {
                add_formula = true;
            }
        });
        if add_formula {
            self.add_live_formula();
        }
        if let Some(err) = &self.live_formula_error {
            theme::fail(ui, err);
        }
        ui.add_space(4.0);
        let mut remove_id = None;
        egui::ScrollArea::vertical()
            .id_salt("live_diff_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for d in &mut self.derived {
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut d.show, "");
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter()
                            .rect_filled(r, CornerRadius::ZERO, p.channel(d.channel));
                        let lbl = ui.label(RichText::new(&d.name).small());
                        if let Some(expr) = &d.expr {
                            lbl.on_hover_text(expr);
                        }
                        ui.label(RichText::new(tr("Chart", "图")).weak().small());
                        ui.add(
                            egui::DragValue::new(&mut d.chart)
                                .range(1..=MAX_CHARTS)
                                .speed(0.05),
                        );
                        if ui.small_button("×").clicked() {
                            remove_id = Some(d.id);
                        }
                    });
                }
                if self.derived.is_empty() {
                    ui.label(
                        RichText::new(tr(
                            "No derived curves yet. Select A / operator / B or enter a formula above.",
                            "暂无衍生曲线。在上方选择 A/运算/B，或直接输入公式添加。",
                        ))
                        .weak()
                        .small(),
                    );
                }
            });
        if let Some(id) = remove_id {
            self.derived.retain(|d| d.id != id);
            if self.live_fft_id == Some(id) {
                self.live_fft_id = None;
            }
            if self.live_step_id == Some(id) {
                self.live_step_id = None;
            }
            if self.live_step_ref_id == Some(id) {
                self.live_step_ref_id = None;
            }
        }
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
