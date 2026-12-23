//! 实时调试数据分析面板：两线求差/衍生曲线、当前窗口 Welford 统计表、Hann 窗 FFT 频谱。

use eframe::egui::{
    self, Align2, CornerRadius, FontId, Pos2, Rect, RichText, Sense, Stroke, StrokeKind, Vec2,
};
use xrdap::lang::tr;
use xrdap::trf;

use crate::gui::app::App;
use crate::gui::csv_viewer::analysis::{compute_fft_xy, fmt_num, nice_ticks};
use crate::gui::csv_viewer::parser::nearest_index;
use crate::gui::model::{DerivedCurve, MathOp, KEEP_S, MAX_POINTS};
use crate::gui::plot::MAX_CHARTS;
use crate::gui::series::Series;
use crate::gui::theme::{self, Palette};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveAnalysisTab {
    Stats,
    Fft,
    Diff,
}

impl App {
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
            chart: chart.clamp(1, MAX_CHARTS),
            show: true,
            channel,
        });
        self.log(trf!(
            "Added derived curve: {name}",
            "已添加衍生曲线：{name}"
        ));
    }

    pub(crate) fn derived_series_in_range(&self, d: &DerivedCurve, x0: f64, x1: f64) -> Series {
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
            .retain(|d| d.a_id != watch_id && d.b_id != watch_id);
        if self.diff_a_id == Some(watch_id) {
            self.diff_a_id = self.watches.first().map(|w| w.id);
        }
        if self.diff_b_id == Some(watch_id) {
            self.diff_b_id = self.watches.get(1).or(self.watches.first()).map(|w| w.id);
        }
        if self.live_fft_id == Some(watch_id) {
            self.live_fft_id = None;
        }
    }

    pub(crate) fn ui_live_analysis(&mut self, ui: &mut egui::Ui) {
        let (x0, x1) = self.plot.last_bounds;
        ui.horizontal(|ui| {
            for (tab, label) in [
                (LiveAnalysisTab::Stats, tr("Stats", "统计表")),
                (LiveAnalysisTab::Fft, tr("FFT Spectrum", "FFT 频谱")),
                (LiveAnalysisTab::Diff, tr("Diff / Math", "两线求差")),
            ] {
                ui.selectable_value(&mut self.analysis_tab, tab, label);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    self.analysis_open = false;
                }
                ui.label(
                    RichText::new(format!(
                        "t: [{x0:.3} .. {x1:.3}] s  Δ={:.3} s",
                        (x1 - x0).max(0.0)
                    ))
                    .monospace()
                    .weak()
                    .small(),
                );
            });
        });
        ui.separator();
        match self.analysis_tab {
            LiveAnalysisTab::Stats => self.ui_live_stats(ui, x0, x1),
            LiveAnalysisTab::Fft => self.ui_live_fft(ui, x0, x1),
            LiveAnalysisTab::Diff => self.ui_live_diff(ui),
        }
    }

    fn ui_live_stats(&self, ui: &mut egui::Ui, x0: f64, x1: f64) {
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

    fn ui_live_fft(&mut self, ui: &mut egui::Ui, x0: f64, x1: f64) {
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
            Pos2::new(rect.left() + 56.0, rect.top() + 8.0),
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
            Stroke::new(1.0_f32, p.fail),
        );
        if let Some(pos) = resp.hover_pos().filter(|pos| inner.contains(*pos)) {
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

    fn ui_live_diff(&mut self, ui: &mut egui::Ui) {
        let p = *Palette::current(ui);
        if self.watches.len() < 2 {
            ui.label(
                RichText::new(tr(
                    "Add at least 2 watch variables to create difference or math curves",
                    "至少添加 2 个监视变量后可创建两线求差/运算曲线",
                ))
                .weak()
                .small(),
            );
            return;
        }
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
                        ui.label(RichText::new(&d.name).small());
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
                            "No derived curves yet. Select A / operator / B above and click Add.",
                            "暂无衍生曲线。在上方选择 A、运算、B 后点击“添加”。",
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
