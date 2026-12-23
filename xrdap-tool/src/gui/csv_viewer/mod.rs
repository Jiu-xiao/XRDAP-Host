//! 离线 CSV 波形分析视图：原生集成自 csv-plotter。
//! 支持多文件加载与拖拽、像素列 min/max 包络抽稀、双 Y 轴/分图联动、
//! 框选/平移/A-B 游标、总览缩略图、SMA 平滑、自定义公式列、窗口统计、
//! Hann 窗 FFT 频谱、虚拟化数据预览，以及 SVG / 窗口 CSV 导出。

pub mod analysis;
pub mod parser;

use std::path::{Path, PathBuf};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, FontId, Margin, Pos2, Rect, RichText, Sense, Stroke,
    StrokeKind, Vec2,
};
use xrdap::lang::tr;
use xrdap::trf;

use super::model::MathOp;
use super::theme::{self, Palette};
use super::widgets::{fill_width, right_to_left_row};
use analysis::{
    compute_sma, compute_stats, compute_step_response, compute_window_fft, eval_formula, fmt_num,
    fmt_x, nice_ticks, AnalysisScope, FftResult,
};
use parser::{load_csv_path, lower_bound, nearest_index, sample_dataset, Dataset};

const MAX_ZOOM_UNDO: usize = 50;
const SMOOTH_OPTIONS: &[usize] = &[0, 3, 5, 9, 15, 25, 51, 101];
const MINIMAP_HEIGHT: f32 = 52.0;

const LIGHT_EXTRA_COLORS: [Color32; 8] = [
    Color32::from_rgb(0x1d, 0x4e, 0xd8),
    Color32::from_rgb(0xb9, 0x1c, 0x1c),
    Color32::from_rgb(0x6d, 0x28, 0xd9),
    Color32::from_rgb(0xc2, 0x41, 0x0c),
    Color32::from_rgb(0x0f, 0x76, 0x6e),
    Color32::from_rgb(0xbe, 0x18, 0x5d),
    Color32::from_rgb(0x4d, 0x7c, 0x0f),
    Color32::from_rgb(0x33, 0x41, 0x55),
];

const DARK_EXTRA_COLORS: [Color32; 8] = [
    Color32::from_rgb(0x60, 0xa5, 0xfa),
    Color32::from_rgb(0xf8, 0x71, 0x71),
    Color32::from_rgb(0xc0, 0x84, 0xfc),
    Color32::from_rgb(0xfb, 0x92, 0x3c),
    Color32::from_rgb(0x2d, 0xd4, 0xbf),
    Color32::from_rgb(0xf4, 0x72, 0xb6),
    Color32::from_rgb(0xa3, 0xe6, 0x35),
    Color32::from_rgb(0xcb, 0xd5, 0xe1),
];

fn series_color(idx: usize, dark: bool) -> Color32 {
    let base = if dark { &theme::DARK } else { &theme::LIGHT };
    let extra = if dark {
        &DARK_EXTRA_COLORS
    } else {
        &LIGHT_EXTRA_COLORS
    };
    let slot = idx % (base.ch.len() + extra.len());
    if slot < base.ch.len() {
        base.ch[slot]
    } else {
        extra[slot - base.ch.len()]
    }
}

fn color_hex(c: Color32) -> String {
    format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    Left,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlotMode {
    Box,
    Pan,
    Cursor,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlotLayout {
    Overlay,
    Split,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineStyle {
    Line,
    Step,
    Scatter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrawerTab {
    Stats,
    Fft,
    Step,
    Diff,
    Raw,
}

#[derive(Debug, Clone)]
pub struct CsvSeries {
    pub id: u64,
    pub dataset_id: u64,
    pub col_index: Option<usize>,
    pub formula: Option<String>,
    pub values: Vec<f64>,
    pub label: String,
    pub full_name: String,
    pub color_idx: usize,
    pub visible: bool,
    pub axis: Axis,
    smooth_cache: Option<(usize, Vec<f64>)>,
}

impl CsvSeries {
    fn color(&self, dark: bool) -> Color32 {
        series_color(self.color_idx, dark)
    }

    fn smoothed(&mut self, window: usize) -> &[f64] {
        if window <= 1 {
            return &self.values;
        }
        let valid = self
            .smooth_cache
            .as_ref()
            .is_some_and(|(w, _)| *w == window);
        if !valid {
            let sm = compute_sma(&self.values, window);
            self.smooth_cache = Some((window, sm));
        }
        self.smooth_cache
            .as_ref()
            .map_or(&self.values, |(_, v)| v.as_slice())
    }
}

#[derive(Debug, Clone, Copy)]
struct ZoomSnapshot {
    x_min: f64,
    x_max: f64,
    y_left: Option<(f64, f64)>,
    y_right: Option<(f64, f64)>,
    split_y_zoom: f64,
    auto_y: bool,
}

#[derive(Debug, Clone)]
struct FftCache {
    series_id: u64,
    x0_bits: u64,
    x1_bits: u64,
    smooth: usize,
    result: Result<FftResult, String>,
}

#[derive(Debug, Clone, Copy)]
enum MinimapDrag {
    Move { offset_frac: f64 },
    Left,
    Right,
    New { anchor_x: f64 },
}

#[derive(Debug, Clone)]
enum DragState {
    BoxSelect {
        start: Pos2,
        cur: Pos2,
        pane_idx: Option<usize>,
    },
    Pan {
        last: Pos2,
        x_start: (f64, f64),
        y_left: Option<(f64, f64)>,
        y_right: Option<(f64, f64)>,
    },
    Minimap(MinimapDrag),
}

pub struct CsvViewer {
    datasets: Vec<Dataset>,
    next_dataset_id: u64,
    series: Vec<CsvSeries>,
    next_series_id: u64,
    next_color_idx: usize,

    x_min: f64,
    x_max: f64,
    y_left: Option<(f64, f64)>,
    y_right: Option<(f64, f64)>,
    split_y_zoom: f64,
    auto_y: bool,
    zoom_stack: Vec<ZoomSnapshot>,

    mode: PlotMode,
    layout: PlotLayout,
    line_style: LineStyle,
    line_width: f32,
    smooth_window: usize,
    show_grid: bool,
    show_legend: bool,

    sidebar_open: bool,
    drawer_open: bool,
    drawer_tab: DrawerTab,
    analysis_scope: AnalysisScope,
    raw_dataset_id: Option<u64>,

    fft_series_id: Option<u64>,
    fft_db: bool,
    fft_cache: Option<FftCache>,

    step_series_id: Option<u64>,
    step_ref_id: Option<u64>,
    step_target_text: String,
    step_settle_pct: f64,

    diff_a_id: Option<u64>,
    diff_b_id: Option<u64>,
    diff_op: MathOp,
    diff_error: Option<String>,

    col_filter: String,
    formula_name: String,
    formula_expr: String,
    formula_dataset_id: Option<u64>,
    formula_error: Option<String>,

    cursor_a: Option<f64>,
    cursor_b: Option<f64>,
    next_cursor_b: bool,
    hover_x: Option<f64>,
    drag: Option<DragState>,

    status_msg: Option<String>,
    error_msg: Option<String>,
    /// 供导出 SVG 时记录最近一次绘图区域尺寸。
    last_plot_size: Vec2,
}

impl Default for CsvViewer {
    fn default() -> Self {
        Self::new()
    }
}

impl CsvViewer {
    pub fn new() -> Self {
        Self {
            datasets: Vec::new(),
            next_dataset_id: 1,
            series: Vec::new(),
            next_series_id: 1,
            next_color_idx: 0,
            x_min: 0.0,
            x_max: 1.0,
            y_left: None,
            y_right: None,
            split_y_zoom: 1.0,
            auto_y: true,
            zoom_stack: Vec::new(),
            mode: PlotMode::Box,
            layout: PlotLayout::Overlay,
            line_style: LineStyle::Line,
            line_width: 1.5,
            smooth_window: 0,
            show_grid: true,
            show_legend: true,
            sidebar_open: true,
            drawer_open: false,
            drawer_tab: DrawerTab::Stats,
            analysis_scope: AnalysisScope::Window,
            raw_dataset_id: None,
            fft_series_id: None,
            fft_db: false,
            fft_cache: None,
            step_series_id: None,
            step_ref_id: None,
            step_target_text: String::new(),
            step_settle_pct: 0.02,
            diff_a_id: None,
            diff_b_id: None,
            diff_op: MathOp::Sub,
            diff_error: None,
            col_filter: String::new(),
            formula_name: String::new(),
            formula_expr: String::new(),
            formula_dataset_id: None,
            formula_error: None,
            cursor_a: None,
            cursor_b: None,
            next_cursor_b: false,
            hover_x: None,
            drag: None,
            status_msg: None,
            error_msg: None,
            last_plot_size: Vec2::new(960.0, 480.0),
        }
    }

    /// 加载一个或多个本地 CSV/TSV/TXT 文件，返回成功数量。
    pub fn load_paths(&mut self, paths: &[PathBuf]) -> usize {
        let mut loaded = 0usize;
        let mut last_err = None;
        for p in paths {
            let id = self.next_dataset_id;
            match load_csv_path(id, p) {
                Ok(ds) => {
                    self.next_dataset_id += 1;
                    self.push_dataset(ds);
                    loaded += 1;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        if loaded > 0 {
            self.reset_view(false);
            self.formula_error = None;
            self.error_msg = last_err;
            self.status_msg = Some(trf!("Loaded {loaded} file(s)", "已加载 {loaded} 个文件"));
        } else if let Some(e) = last_err {
            self.error_msg = Some(e);
        }
        loaded
    }

    pub fn load_sample(&mut self) {
        let id = self.next_dataset_id;
        self.next_dataset_id += 1;
        let ds = sample_dataset(id);
        self.push_dataset(ds);
        self.reset_view(false);
        self.formula_error = None;
        self.error_msg = None;
        self.status_msg = Some(tr("Loaded built-in sample data", "已加载示例波形数据").into());
    }

    /// 导入从实时调试构建的内存快照 `Dataset`（零磁盘读写）。
    pub fn push_live_dataset(&mut self, mut ds: Dataset) {
        let id = self.next_dataset_id;
        self.next_dataset_id += 1;
        ds.id = id;
        let ds_name = ds.name.clone();
        let prev_len = self.series.len();
        self.push_dataset(ds);
        self.raw_dataset_id = Some(id);
        self.formula_dataset_id = Some(id);
        if let Some(first_vis) = self.series[prev_len..]
            .iter()
            .find(|s| s.visible)
            .or_else(|| self.series[prev_len..].first())
            .map(|s| s.id)
        {
            self.fft_series_id = Some(first_vis);
            self.step_series_id = Some(first_vis);
        }
        self.reset_view(false);
        self.formula_error = None;
        self.error_msg = None;
        self.status_msg = Some(trf!(
            "Imported live snapshot: {ds_name}",
            "已导入实时曲线快照：{ds_name}"
        ));
    }

    fn push_dataset(&mut self, ds: Dataset) {
        let ds_id = ds.id;
        let multi = !self.datasets.is_empty();
        let mut auto_visible = 0usize;
        for col in &ds.columns {
            if !col.is_numeric || ds.x_col == Some(col.index) {
                continue;
            }
            let visible = if is_time_like_col(&col.short_name) {
                false
            } else if auto_visible < 4 {
                auto_visible += 1;
                true
            } else {
                false
            };
            let label = if multi {
                format!("{} · {}", ds.name, col.short_name)
            } else {
                col.short_name.clone()
            };
            let s_id = self.next_series_id;
            self.next_series_id += 1;
            let color_idx = self.next_color_idx;
            self.next_color_idx += 1;
            self.series.push(CsvSeries {
                id: s_id,
                dataset_id: ds_id,
                col_index: Some(col.index),
                formula: None,
                values: col.values.clone(),
                label,
                full_name: col.name.clone(),
                color_idx,
                visible,
                axis: Axis::Left,
                smooth_cache: None,
            });
        }
        if self.raw_dataset_id.is_none() {
            self.raw_dataset_id = Some(ds_id);
        }
        if self.formula_dataset_id.is_none() {
            self.formula_dataset_id = Some(ds_id);
        }
        if self.fft_series_id.is_none() {
            self.fft_series_id = self.series.iter().find(|s| s.visible).map(|s| s.id);
        }
        if self.step_series_id.is_none() {
            self.step_series_id = self.series.iter().find(|s| s.visible).map(|s| s.id);
        }
        self.datasets.push(ds);
        self.fft_cache = None;
    }

    fn prune_series_refs(&mut self) {
        let has = |series: &[CsvSeries], sid: u64| series.iter().any(|s| s.id == sid);
        if self
            .fft_series_id
            .is_some_and(|sid| !has(&self.series, sid))
        {
            self.fft_series_id = self.series.iter().find(|s| s.visible).map(|s| s.id);
        }
        if self
            .step_series_id
            .is_some_and(|sid| !has(&self.series, sid))
        {
            self.step_series_id = self.series.iter().find(|s| s.visible).map(|s| s.id);
        }
        if self.step_ref_id.is_some_and(|sid| !has(&self.series, sid)) {
            self.step_ref_id = None;
        }
        if self.diff_a_id.is_some_and(|sid| !has(&self.series, sid)) {
            self.diff_a_id = None;
        }
        if self.diff_b_id.is_some_and(|sid| !has(&self.series, sid)) {
            self.diff_b_id = None;
        }
    }

    fn remove_dataset(&mut self, ds_id: u64) {
        self.datasets.retain(|d| d.id != ds_id);
        self.series.retain(|s| s.dataset_id != ds_id);
        if self.raw_dataset_id == Some(ds_id) {
            self.raw_dataset_id = self.datasets.first().map(|d| d.id);
        }
        if self.formula_dataset_id == Some(ds_id) {
            self.formula_dataset_id = self.datasets.first().map(|d| d.id);
        }
        self.prune_series_refs();
        self.fft_cache = None;
        self.reset_view(false);
    }

    fn clear_all(&mut self) {
        self.datasets.clear();
        self.series.clear();
        self.zoom_stack.clear();
        self.cursor_a = None;
        self.cursor_b = None;
        self.hover_x = None;
        self.raw_dataset_id = None;
        self.formula_dataset_id = None;
        self.fft_series_id = None;
        self.fft_cache = None;
        self.step_series_id = None;
        self.step_ref_id = None;
        self.diff_a_id = None;
        self.diff_b_id = None;
        self.diff_error = None;
        self.formula_error = None;
        self.error_msg = None;
        self.status_msg = None;
        self.next_color_idx = 0;
        self.drag = None;
        self.x_min = 0.0;
        self.x_max = 1.0;
        self.y_left = None;
        self.y_right = None;
        self.split_y_zoom = 1.0;
        self.auto_y = true;
    }

    fn full_x_bounds(&self) -> (f64, f64) {
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for ds in &self.datasets {
            for &x in &ds.x_arr {
                if x.is_finite() {
                    lo = lo.min(x);
                    hi = hi.max(x);
                }
            }
        }
        if !lo.is_finite() || !hi.is_finite() {
            (0.0, 1.0)
        } else if (hi - lo).abs() < 1e-12 {
            (lo - 0.5, hi + 0.5)
        } else {
            (lo, hi)
        }
    }

    fn push_zoom(&mut self) {
        self.zoom_stack.push(ZoomSnapshot {
            x_min: self.x_min,
            x_max: self.x_max,
            y_left: self.y_left,
            y_right: self.y_right,
            split_y_zoom: self.split_y_zoom,
            auto_y: self.auto_y,
        });
        if self.zoom_stack.len() > MAX_ZOOM_UNDO {
            self.zoom_stack.remove(0);
        }
    }

    fn undo_zoom(&mut self) {
        if let Some(snap) = self.zoom_stack.pop() {
            self.x_min = snap.x_min;
            self.x_max = snap.x_max;
            self.y_left = snap.y_left;
            self.y_right = snap.y_right;
            self.split_y_zoom = snap.split_y_zoom;
            self.auto_y = snap.auto_y;
        }
    }

    fn reset_view(&mut self, record_undo: bool) {
        if record_undo && !self.datasets.is_empty() {
            self.push_zoom();
        }
        let (lo, hi) = self.full_x_bounds();
        self.x_min = lo;
        self.x_max = hi;
        self.y_left = None;
        self.y_right = None;
        self.split_y_zoom = 1.0;
        self.auto_y = true;
    }

    fn clamp_x_span(&self, span: f64) -> f64 {
        let (full_lo, full_hi) = self.full_x_bounds();
        let full_span = (full_hi - full_lo).max(1e-9);
        let min_span = (full_span * 1e-7).max(1e-9);
        let max_span = (full_span * 5.0).max(min_span * 10.0);
        span.clamp(min_span, max_span)
    }

    fn zoom_x_center(&mut self, factor: f64) {
        if self.datasets.is_empty() {
            return;
        }
        self.push_zoom();
        let center = 0.5 * (self.x_min + self.x_max);
        let new_span = self.clamp_x_span((self.x_max - self.x_min).max(1e-12) * factor);
        let half = 0.5 * new_span;
        self.x_min = center - half;
        self.x_max = center + half;
    }

    fn pan_x_fraction(&mut self, frac: f64) {
        if self.datasets.is_empty() {
            return;
        }
        let span = (self.x_max - self.x_min).max(1e-12);
        let delta = span * frac;
        self.x_min += delta;
        self.x_max += delta;
    }

    fn add_formula(&mut self) {
        let Some(ds_id) = self
            .formula_dataset_id
            .or_else(|| self.datasets.first().map(|d| d.id))
        else {
            self.formula_error = Some(tr("Load a CSV file first", "请先加载 CSV 文件").into());
            return;
        };
        let expr = self.formula_expr.trim().to_string();
        if expr.is_empty() {
            self.formula_error = Some(tr("Enter an expression", "请输入公式表达式").into());
            return;
        }
        let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) else {
            return;
        };
        match eval_formula(&expr, ds) {
            Ok(values) => {
                let name = if self.formula_name.trim().is_empty() {
                    expr.clone()
                } else {
                    self.formula_name.trim().to_string()
                };
                let label = if self.datasets.len() > 1 {
                    format!("{} · {name}", ds.name)
                } else {
                    name.clone()
                };
                let id = self.next_series_id;
                self.next_series_id += 1;
                let color_idx = self.next_color_idx;
                self.next_color_idx += 1;
                self.series.push(CsvSeries {
                    id,
                    dataset_id: ds_id,
                    col_index: None,
                    formula: Some(expr),
                    values,
                    label,
                    full_name: name,
                    color_idx,
                    visible: true,
                    axis: Axis::Left,
                    smooth_cache: None,
                });
                self.formula_error = None;
                self.formula_name.clear();
                self.fft_cache = None;
                self.status_msg = Some(tr("Formula series added", "已添加公式曲线").into());
            }
            Err(e) => {
                self.formula_error = Some(e);
            }
        }
    }

    fn add_quick_diff(&mut self) {
        let vis: Vec<(u64, u64)> = self
            .series
            .iter()
            .filter(|s| s.visible)
            .take(2)
            .map(|s| (s.dataset_id, s.id))
            .collect();
        if vis.len() < 2 || vis[0].0 != vis[1].0 {
            self.diff_error = Some(
                tr(
                    "Select 2 visible curves from the same file first",
                    "请先在同一文件中勾选两条可见曲线",
                )
                .into(),
            );
            return;
        }
        self.add_diff_pair(vis[0].1, vis[1].1, MathOp::Sub);
    }

    fn add_diff_pair(&mut self, a_id: u64, b_id: u64, op: MathOp) {
        let (Some(sa), Some(sb)) = (
            self.series.iter().find(|s| s.id == a_id),
            self.series.iter().find(|s| s.id == b_id),
        ) else {
            return;
        };
        if sa.dataset_id != sb.dataset_id {
            self.diff_error = Some(
                tr(
                    "Both curves must come from the same file",
                    "两条曲线必须来自同一个文件",
                )
                .into(),
            );
            return;
        }
        let ds_id = sa.dataset_id;
        let len = sa.values.len().min(sb.values.len());
        let values: Vec<f64> = (0..len)
            .map(|i| op.apply(sa.values[i], sb.values[i]))
            .collect();
        let name = op.label(&sa.label, &sb.label);
        let expr = match (sa.col_index, sb.col_index, op) {
            (Some(ca), Some(cb), MathOp::Sub) => format!("c{ca} - c{cb}"),
            (Some(ca), Some(cb), MathOp::AbsSub) => format!("abs(c{ca} - c{cb})"),
            (Some(ca), Some(cb), MathOp::Add) => format!("c{ca} + c{cb}"),
            _ => name.clone(),
        };
        let id = self.next_series_id;
        self.next_series_id += 1;
        let color_idx = self.next_color_idx;
        self.next_color_idx += 1;
        self.series.push(CsvSeries {
            id,
            dataset_id: ds_id,
            col_index: None,
            formula: Some(expr),
            values,
            label: name.clone(),
            full_name: name,
            color_idx,
            visible: true,
            axis: Axis::Left,
            smooth_cache: None,
        });
        self.diff_error = None;
        self.fft_cache = None;
        self.status_msg = Some(tr("Derived curve added", "已添加求差/运算曲线").into());
    }

    fn dataset_by_id(&self, id: u64) -> Option<&Dataset> {
        self.datasets.iter().find(|d| d.id == id)
    }

    /// 切换数据集的 X 轴列时同步 `self.series`：移除新 X 列，并把旧 X 列加回候选列表（默认隐藏）。
    fn sync_x_column(&mut self, ds_id: u64, old_x: Option<usize>, new_x: Option<usize>) {
        if let Some(nx) = new_x {
            self.series
                .retain(|s| !(s.dataset_id == ds_id && s.col_index == Some(nx)));
        }
        if let Some(ox) = old_x {
            let exists = self
                .series
                .iter()
                .any(|s| s.dataset_id == ds_id && s.col_index == Some(ox));
            if !exists {
                let multi = self.datasets.len() > 1;
                if let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) {
                    if let Some(col) = ds.columns.get(ox).filter(|c| c.is_numeric) {
                        let label = if multi {
                            format!("{} · {}", ds.name, col.short_name)
                        } else {
                            col.short_name.clone()
                        };
                        let id = self.next_series_id;
                        self.next_series_id += 1;
                        let color_idx = self.next_color_idx;
                        self.next_color_idx += 1;
                        self.series.push(CsvSeries {
                            id,
                            dataset_id: ds_id,
                            col_index: Some(col.index),
                            formula: None,
                            values: col.values.clone(),
                            label,
                            full_name: col.name.clone(),
                            color_idx,
                            visible: false,
                            axis: Axis::Left,
                            smooth_cache: None,
                        });
                    }
                }
            }
        }
        self.prune_series_refs();
    }

    fn visible_y_bounds(&mut self, axis: Option<Axis>) -> (f64, f64) {
        let x0 = self.x_min;
        let x1 = self.x_max;
        let smooth = self.smooth_window;
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for s in &mut self.series {
            if !s.visible || axis.is_some_and(|a| s.axis != a) {
                continue;
            }
            let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) else {
                continue;
            };
            let (i0, i1) = ds.range_indices(x0, x1);
            let ys = s.smoothed(smooth);
            for i in i0..=i1 {
                let x = ds.x_arr[i];
                if ds.is_monotonic_x && (x < x0 || x > x1) {
                    continue;
                }
                let y = ys[i];
                if y.is_finite() {
                    lo = lo.min(y);
                    hi = hi.max(y);
                }
            }
        }
        pad_y_bounds(lo, hi)
    }

    fn series_y_bounds(ds: &Dataset, ys: &[f64], x0: f64, x1: f64) -> (f64, f64) {
        let (i0, i1) = ds.range_indices(x0, x1);
        let mut lo = f64::INFINITY;
        let mut hi = f64::NEG_INFINITY;
        for i in i0..=i1 {
            let x = ds.x_arr[i];
            if ds.is_monotonic_x && (x < x0 || x > x1) {
                continue;
            }
            let y = ys[i];
            if y.is_finite() {
                lo = lo.min(y);
                hi = hi.max(y);
            }
        }
        pad_y_bounds(lo, hi)
    }

    fn has_right_axis(&self) -> bool {
        self.series
            .iter()
            .any(|s| s.visible && s.axis == Axis::Right)
    }

    /// 渲染离线 CSV 分析的完整界面（顶栏模式切换以下的所有区域）。
    pub fn show(&mut self, ctx: &egui::Context) {
        self.handle_shortcuts(ctx);
        let p = Palette::of(ctx.theme());

        egui::TopBottomPanel::top("csv_toolbar")
            .frame(
                egui::Frame::new()
                    .fill(p.paper)
                    .inner_margin(Margin::symmetric(16, 8)),
            )
            .show(ctx, |ui| self.ui_toolbar(ui, ctx));

        if self.sidebar_open {
            egui::SidePanel::left("csv_sidebar")
                .resizable(true)
                .default_width(292.0)
                .width_range(220.0..=460.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.paper)
                        .inner_margin(Margin::symmetric(10, 8)),
                )
                .show(ctx, |ui| self.ui_sidebar(ui));
        }

        if self.drawer_open && !self.datasets.is_empty() {
            egui::TopBottomPanel::bottom("csv_drawer")
                .resizable(true)
                .default_height(210.0)
                .height_range(120.0..=460.0)
                .frame(
                    egui::Frame::new()
                        .fill(p.raised)
                        .inner_margin(Margin::symmetric(16, 8)),
                )
                .show(ctx, |ui| self.ui_drawer(ui));
        }

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(p.paper)
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                if self.datasets.is_empty() {
                    self.ui_empty_state(ui);
                } else {
                    self.ui_main_view(ui);
                }
            });

        self.ui_drop_overlay(ctx);
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let mut open_dialog = false;
        ctx.input(|i| {
            if i.modifiers.command && i.key_pressed(egui::Key::O) {
                open_dialog = true;
                return;
            }
            if i.modifiers.command || i.modifiers.alt {
                return;
            }
            if i.key_pressed(egui::Key::B) {
                self.mode = PlotMode::Box;
            } else if i.key_pressed(egui::Key::P) {
                self.mode = PlotMode::Pan;
            } else if i.key_pressed(egui::Key::M) {
                self.mode = PlotMode::Cursor;
            } else if i.key_pressed(egui::Key::A) {
                self.auto_y = true;
                self.y_left = None;
                self.y_right = None;
                self.split_y_zoom = 1.0;
            } else if i.key_pressed(egui::Key::Z) {
                self.undo_zoom();
            } else if i.key_pressed(egui::Key::R) || i.key_pressed(egui::Key::Num0) {
                self.reset_view(true);
            } else if i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals) {
                self.zoom_x_center(0.75);
            } else if i.key_pressed(egui::Key::Minus) {
                self.zoom_x_center(1.33);
            } else if i.key_pressed(egui::Key::ArrowLeft) {
                self.pan_x_fraction(-0.15);
            } else if i.key_pressed(egui::Key::ArrowRight) {
                self.pan_x_fraction(0.15);
            } else if i.key_pressed(egui::Key::F) {
                self.drawer_open = !self.drawer_open;
            }
        });
        if open_dialog {
            self.open_file_dialog();
        }
    }

    fn open_file_dialog(&mut self) {
        if let Some(paths) = rfd::FileDialog::new()
            .add_filter("CSV / TSV / TXT", &["csv", "tsv", "txt", "log"])
            .pick_files()
        {
            self.load_paths(&paths);
        }
    }

    fn ui_toolbar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let dark = ctx.theme() == egui::Theme::Dark;
        ui.horizontal_wrapped(|ui| {
            ui.toggle_value(&mut self.sidebar_open, tr("Sidebar", "侧栏"))
                .on_hover_text(tr(
                    "Toggle signal & file sidebar",
                    "展开/收起文件与变量侧栏",
                ));
            if ui
                .button(tr("Open CSV…", "打开 CSV…"))
                .on_hover_text("Ctrl+O")
                .clicked()
            {
                self.open_file_dialog();
            }
            if ui
                .add_enabled(
                    !self.datasets.is_empty(),
                    egui::Button::new(tr("Clear", "清空")),
                )
                .clicked()
            {
                self.clear_all();
            }
            ui.separator();

            for (m, label, tip) in [
                (
                    PlotMode::Box,
                    tr("Box", "框选"),
                    tr(
                        "B: horizontal drag zooms X (auto Y); vertical drag >=18px locks Y",
                        "B：横拉缩放 X（保持自动 Y）；纵向拖 >=18px 锁定 Y",
                    ),
                ),
                (
                    PlotMode::Pan,
                    tr("Pan", "平移"),
                    tr(
                        "P: drag to pan (or Shift/middle drag)",
                        "P：拖拽平移（也可用 Shift/中键）",
                    ),
                ),
                (
                    PlotMode::Cursor,
                    tr("Cursor", "游标"),
                    tr(
                        "M: click to place A/B cursors",
                        "M：点击放置 A/B 游标测 ΔX / ΔY / 频率",
                    ),
                ),
            ] {
                if ui
                    .selectable_label(self.mode == m, label)
                    .on_hover_text(tip)
                    .clicked()
                {
                    self.mode = m;
                }
            }
            ui.separator();

            for (l, label) in [
                (PlotLayout::Overlay, tr("Overlay", "叠加")),
                (PlotLayout::Split, tr("Split", "分图")),
            ] {
                if ui.selectable_label(self.layout == l, label).clicked() {
                    self.layout = l;
                }
            }
            ui.separator();

            let auto_resp = ui
                .toggle_value(&mut self.auto_y, tr("Auto Y", "自动Y"))
                .on_hover_text("A");
            if auto_resp.clicked() && self.auto_y {
                self.y_left = None;
                self.y_right = None;
                self.split_y_zoom = 1.0;
            }
            if ui
                .add_enabled(
                    !self.zoom_stack.is_empty(),
                    egui::Button::new(tr("Undo", "撤销")),
                )
                .on_hover_text("Z")
                .clicked()
            {
                self.undo_zoom();
            }
            if ui
                .add_enabled(!self.datasets.is_empty(), egui::Button::new("+"))
                .on_hover_text(tr("Zoom in (+)", "放大中心 (+)"))
                .clicked()
            {
                self.zoom_x_center(0.75);
            }
            if ui
                .add_enabled(!self.datasets.is_empty(), egui::Button::new("−"))
                .on_hover_text(tr("Zoom out (-)", "缩小中心 (-)"))
                .clicked()
            {
                self.zoom_x_center(1.33);
            }
            if ui
                .add_enabled(
                    !self.datasets.is_empty(),
                    egui::Button::new(tr("Reset", "重置")),
                )
                .on_hover_text("R / 0 / Double-click")
                .clicked()
            {
                self.reset_view(true);
            }
            ui.separator();

            ui.toggle_value(&mut self.drawer_open, tr("Data Analysis", "数据分析"))
                .on_hover_text(tr(
                    "F: Stats / FFT / Diff / Raw preview",
                    "F：统计表 / FFT 频谱 / 两线求差 / 数据预览",
                ));

            ui.menu_button(tr("Export", "导出"), |ui| {
                let enabled = !self.datasets.is_empty() && self.series.iter().any(|s| s.visible);
                if ui
                    .add_enabled(enabled, egui::Button::new(tr("Export SVG…", "导出 SVG…")))
                    .clicked()
                {
                    ui.close();
                    self.export_svg_dialog(dark);
                }
                if ui
                    .add_enabled(
                        enabled,
                        egui::Button::new(tr("Export window CSV…", "导出窗口 CSV…")),
                    )
                    .clicked()
                {
                    ui.close();
                    self.export_window_csv_dialog();
                }
            });

            if let Some(err) = &self.error_msg {
                ui.separator();
                theme::fail(ui, err);
            } else if let Some(msg) = &self.status_msg {
                ui.separator();
                ui.label(RichText::new(msg).weak().small());
            }
        });
    }

    fn ui_empty_state(&mut self, ui: &mut egui::Ui) {
        let p = Palette::current(ui);
        let rect = ui.available_rect_before_wrap();
        ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((rect.height() * 0.28).max(24.0));
                theme::path_label(ui, "XRDAP / CSV VIEWER");
                ui.add_space(6.0);
                ui.label(
                    RichText::new(tr(
                        "Drop CSV / TSV / TXT files here to analyze",
                        "拖拽 CSV / TSV / TXT 文件到窗口即可离线分析",
                    ))
                    .text_style(egui::TextStyle::Heading),
                );
                ui.add_space(8.0);
                ui.label(
                    RichText::new(tr(
                        "Envelope decimation · Dual Y / Split · A/B Cursors · Formula columns · Stats · Hann FFT · SVG / CSV export",
                        "包络抽稀 · 双 Y 轴/分图联动 · A/B 游标 · 公式列 · 窗口统计 · Hann FFT 频谱 · SVG/窗口 CSV 导出",
                    ))
                    .color(p.ink_muted),
                );
                ui.add_space(16.0);
                let open_text = tr("Open CSV…", "打开 CSV…");
                let sample_text = tr("Load sample", "加载示例波形");
                let btn_font = ui.style().text_styles[&egui::TextStyle::Button].clone();
                let open_w = ui
                    .painter()
                    .layout_no_wrap(open_text.into(), btn_font.clone(), p.on_ink)
                    .size()
                    .x
                    + 32.0;
                let sample_w = ui
                    .painter()
                    .layout_no_wrap(sample_text.into(), btn_font, p.ink)
                    .size()
                    .x
                    + ui.spacing().button_padding.x * 2.0
                    + 4.0;
                let total_w = open_w + ui.spacing().item_spacing.x + sample_w;
                ui.allocate_ui(Vec2::new(total_w, 36.0), |ui| {
                    ui.horizontal(|ui| {
                        if theme::primary_button(ui, open_text).clicked() {
                            self.open_file_dialog();
                        }
                        if ui.button(sample_text).clicked() {
                            self.load_sample();
                        }
                    });
                });
            });
        });
    }

    fn ui_sidebar(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        let max_w = ui.available_width().max(120.0);
        egui::ScrollArea::vertical()
            .id_salt("csv_sidebar_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_max_width(max_w);
                theme::path_label(ui, "CSV / FILES");
                if self.datasets.is_empty() {
                    ui.label(
                        RichText::new(tr("No files loaded", "尚未加载文件"))
                            .weak()
                            .small(),
                    );
                } else {
                    let mut remove_id = None;
                    let mut x_changes: Vec<(u64, Option<usize>, Option<usize>)> = Vec::new();
                    for ds in &mut self.datasets {
                        theme::card(ui, |ui| {
                            ui.set_max_width(ui.available_width());
                            compact_rtl_row(ui, 22.0, |ui| {
                                if ui
                                    .small_button("×")
                                    .on_hover_text(tr("Remove file", "移除文件"))
                                    .clicked()
                                {
                                    remove_id = Some(ds.id);
                                }
                                ui.with_layout(
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(RichText::new(&ds.name).strong())
                                                .truncate(),
                                        )
                                        .on_hover_text(ds.path.as_deref().unwrap_or(&ds.name));
                                    },
                                );
                            });
                            let delim_name = match ds.delim {
                                ',' => "CSV",
                                '\t' => "TSV",
                                ';' => ";",
                                _ => "WS",
                            };
                            ui.label(
                                RichText::new(format!(
                                    "{} rows · {} cols · {delim_name} · {}",
                                    ds.rows,
                                    ds.columns.len(),
                                    fmt_bytes(ds.size)
                                ))
                                .weak()
                                .small(),
                            );
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("X").small());
                                let cur_name = ds
                                    .x_col
                                    .and_then(|c| ds.columns.get(c))
                                    .map_or("Row #", |c| c.short_name.as_str());
                                let prev = ds.x_col;
                                let cb_w = (ui.available_width() - 12.0).clamp(60.0, 260.0);
                                egui::ComboBox::from_id_salt(("csv_x_col", ds.id))
                                    .selected_text(truncate_chars(cur_name, 24))
                                    .width(cb_w)
                                    .show_ui(ui, |ui| {
                                        ui.selectable_value(&mut ds.x_col, None, "Row # (index)");
                                        for c in &ds.columns {
                                            if c.is_numeric {
                                                ui.selectable_value(
                                                    &mut ds.x_col,
                                                    Some(c.index),
                                                    &c.short_name,
                                                );
                                            }
                                        }
                                    });
                                if ds.x_col != prev {
                                    ds.refresh_x();
                                    x_changes.push((ds.id, prev, ds.x_col));
                                }
                            });
                        });
                        ui.add_space(4.0);
                    }
                    if !x_changes.is_empty() {
                        for (ds_id, old_x, new_x) in x_changes {
                            self.sync_x_column(ds_id, old_x, new_x);
                        }
                        self.fft_cache = None;
                        self.reset_view(false);
                    }
                    if let Some(id) = remove_id {
                        self.remove_dataset(id);
                    }
                }

                ui.add_space(8.0);
                theme::card(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    theme::path_label(ui, "CSV / SIGNALS");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.col_filter)
                            .hint_text(tr("Filter signals…", "搜索列名…"))
                            .desired_width(fill_width(ui)),
                    );
                    ui.horizontal(|ui| {
                        if ui.small_button(tr("All", "全选")).clicked() {
                            let q = self.col_filter.to_ascii_lowercase();
                            for s in &mut self.series {
                                if q.is_empty()
                                    || s.label.to_ascii_lowercase().contains(&q)
                                    || s.full_name.to_ascii_lowercase().contains(&q)
                                {
                                    s.visible = true;
                                }
                            }
                        }
                        if ui.small_button(tr("None", "全不选")).clicked() {
                            let q = self.col_filter.to_ascii_lowercase();
                            for s in &mut self.series {
                                if q.is_empty()
                                    || s.label.to_ascii_lowercase().contains(&q)
                                    || s.full_name.to_ascii_lowercase().contains(&q)
                                {
                                    s.visible = false;
                                }
                            }
                        }
                    });

                    let q = self.col_filter.to_ascii_lowercase();
                    let mut remove_formula = None;
                    let mut axis_changed = false;
                    for s in &mut self.series {
                        if !q.is_empty()
                            && !s.label.to_ascii_lowercase().contains(&q)
                            && !s.full_name.to_ascii_lowercase().contains(&q)
                        {
                            continue;
                        }
                        let c = s.color(dark);
                        compact_rtl_row(ui, 24.0, |ui| {
                            let is_formula = s.formula.is_some();
                            if is_formula && ui.small_button("×").clicked() {
                                remove_formula = Some(s.id);
                            }
                            let ax_text = match s.axis {
                                Axis::Left => "L",
                                Axis::Right => "R",
                            };
                            if ui
                                .selectable_label(s.axis == Axis::Right, ax_text)
                                .on_hover_text(tr("Toggle Left / Right Y axis", "切换左 / 右 Y 轴"))
                                .clicked()
                            {
                                s.axis = match s.axis {
                                    Axis::Left => Axis::Right,
                                    Axis::Right => Axis::Left,
                                };
                                axis_changed = true;
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                ui.checkbox(&mut s.visible, "");
                                let (dot_rect, _) =
                                    ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                                ui.painter().rect_filled(dot_rect, CornerRadius::ZERO, c);
                                ui.add(egui::Label::new(RichText::new(&s.label).small()).truncate())
                                    .on_hover_text(match (&s.formula, s.col_index) {
                                        (Some(expr), _) => format!("{} = {expr}", s.full_name),
                                        (None, Some(ci)) => format!("c{ci}: {}", s.full_name),
                                        _ => s.full_name.clone(),
                                    });
                            });
                        });
                    }
                    if axis_changed {
                        self.y_left = None;
                        self.y_right = None;
                    }
                    if let Some(id) = remove_formula {
                        self.series.retain(|s| s.id != id);
                        self.prune_series_refs();
                        self.fft_cache = None;
                    }
                });

                ui.add_space(8.0);
                theme::card(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    theme::path_label(ui, "CSV / FORMULA");
                    if self.datasets.len() > 1 {
                        let cur_ds = self
                            .formula_dataset_id
                            .and_then(|id| self.datasets.iter().find(|d| d.id == id))
                            .or_else(|| self.datasets.first());
                        let cur_name = cur_ds.map_or("-", |d| d.name.as_str());
                        egui::ComboBox::from_id_salt("csv_formula_ds")
                            .selected_text(truncate_chars(cur_name, 24))
                            .width(fill_width(ui))
                            .show_ui(ui, |ui| {
                                for d in &self.datasets {
                                    ui.selectable_value(
                                        &mut self.formula_dataset_id,
                                        Some(d.id),
                                        &d.name,
                                    );
                                }
                            });
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.formula_name)
                            .hint_text(tr("Name (optional)", "曲线名（可选）"))
                            .desired_width(fill_width(ui)),
                    );
                    right_to_left_row(ui, |ui| {
                        let mut submit = ui
                            .button(tr("Add", "添加"))
                            .on_hover_text(
                                "支持 + - * / ^ ()、pi/e/x/i、c0/c1.../含 . 列名，以及 abs/sqrt/sin/cos/tan/log/log10/exp/min/max/hypot/clamp/diff/deriv/sma/ema/cum/int/detrend",
                            )
                            .clicked();
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.formula_expr)
                                .hint_text("c1 - c2, deriv(c1), sma(c1,9)")
                                .desired_width(fill_width(ui)),
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            submit = true;
                        }
                        if submit {
                            self.add_formula();
                        }
                    });
                    if let Some(err) = &self.formula_error {
                        ui.label(RichText::new(err).small().color(Palette::current(ui).fail));
                    }
                });

                ui.add_space(8.0);
                theme::card(ui, |ui| {
                    ui.set_max_width(ui.available_width());
                    theme::path_label(ui, "CSV / DISPLAY");
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new(tr("Style", "线型")).small());
                        for (st, txt) in [
                            (LineStyle::Line, tr("Line", "折线")),
                            (LineStyle::Step, tr("Step", "阶梯")),
                            (LineStyle::Scatter, tr("Dot", "散点")),
                        ] {
                            ui.selectable_value(&mut self.line_style, st, txt);
                        }
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(tr("Width", "线宽")).small());
                        ui.spacing_mut().slider_width =
                            (ui.available_width() - 96.0).clamp(50.0, 150.0);
                        ui.add(egui::Slider::new(&mut self.line_width, 1.0..=4.0).step_by(0.5));
                    });
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(tr("SMA", "平滑")).small());
                        let label = if self.smooth_window <= 1 {
                            tr("Off", "关").to_string()
                        } else {
                            format!("{} pt", self.smooth_window)
                        };
                        egui::ComboBox::from_id_salt("csv_smooth")
                            .selected_text(label)
                            .width(90.0)
                            .show_ui(ui, |ui| {
                                for &w in SMOOTH_OPTIONS {
                                    let t = if w <= 1 {
                                        tr("Off", "关").to_string()
                                    } else {
                                        format!("{w} pt")
                                    };
                                    ui.selectable_value(&mut self.smooth_window, w, t);
                                }
                            });
                    });
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.show_grid, tr("Grid", "网格"));
                        ui.checkbox(&mut self.show_legend, tr("Legend", "图例"));
                    });
                });
            });
    }

    fn ui_main_view(&mut self, ui: &mut egui::Ui) {
        if self.cursor_a.is_some() || self.cursor_b.is_some() {
            self.ui_cursor_strip(ui);
            ui.add_space(4.0);
        }

        let plot_h = (ui.available_height() - MINIMAP_HEIGHT - 10.0).max(160.0);
        let plot_size = Vec2::new(ui.available_width(), plot_h);
        self.last_plot_size = plot_size;
        let (outer, _) = ui.allocate_exact_size(plot_size, Sense::hover());

        match self.layout {
            PlotLayout::Overlay => self.draw_overlay_plot(ui, outer),
            PlotLayout::Split => self.draw_split_plots(ui, outer),
        }

        ui.add_space(6.0);
        self.ui_minimap(ui);
    }

    fn ui_cursor_strip(&mut self, ui: &mut egui::Ui) {
        let p = Palette::current(ui);
        let dark = ui.visuals().dark_mode;
        let span = (self.x_max - self.x_min).max(1e-12);
        egui::Frame::new()
            .fill(p.raised)
            .stroke(Stroke::new(1.0_f32, p.line))
            .inner_margin(Margin::symmetric(8, 4))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(a) = self.cursor_a {
                        ui.label(
                            RichText::new(format!("A: {}", fmt_x(a, span)))
                                .monospace()
                                .small()
                                .color(p.ink),
                        );
                    }
                    if let Some(b) = self.cursor_b {
                        ui.label(
                            RichText::new(format!("B: {}", fmt_x(b, span)))
                                .monospace()
                                .small()
                                .color(p.ink_muted),
                        );
                    }
                    if let (Some(a), Some(b)) = (self.cursor_a, self.cursor_b) {
                        let dx = b - a;
                        let freq = if dx.abs() > 1e-12 {
                            format!("{:.3} Hz", 1.0 / dx.abs())
                        } else {
                            "—".into()
                        };
                        ui.label(
                            RichText::new(format!("ΔX: {} ({freq})", fmt_x(dx, span)))
                                .monospace()
                                .small(),
                        );
                        for s in &self.series {
                            if !s.visible {
                                continue;
                            }
                            if let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) {
                                let ya = nearest_index(&ds.x_arr, ds.is_monotonic_x, a)
                                    .and_then(|i| s.values.get(i))
                                    .copied();
                                let yb = nearest_index(&ds.x_arr, ds.is_monotonic_x, b)
                                    .and_then(|i| s.values.get(i))
                                    .copied();
                                if let (Some(va), Some(vb)) = (ya, yb) {
                                    if va.is_finite() && vb.is_finite() {
                                        ui.label(
                                            RichText::new(format!(
                                                "{}: Δ{}",
                                                s.label,
                                                fmt_num(vb - va, 4)
                                            ))
                                            .monospace()
                                            .small()
                                            .color(s.color(dark)),
                                        );
                                    }
                                }
                            }
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button(tr("Clear A/B", "清除游标")).clicked() {
                            self.cursor_a = None;
                            self.cursor_b = None;
                            self.next_cursor_b = false;
                        }
                    });
                });
            });
    }

    fn draw_overlay_plot(&mut self, ui: &mut egui::Ui, outer: Rect) {
        let p = *Palette::current(ui);
        let dark = ui.visuals().dark_mode;
        let has_right = self.has_right_axis();
        let left_m = 62.0;
        let right_m = if has_right { 62.0 } else { 14.0 };
        let top_m = 10.0;
        let bot_m = 24.0;
        let inner = Rect::from_min_max(
            Pos2::new(outer.left() + left_m, outer.top() + top_m),
            Pos2::new(outer.right() - right_m, outer.bottom() - bot_m),
        );
        if inner.width() < 20.0 || inner.height() < 20.0 {
            return;
        }

        let (yl0, yl1) = if self.auto_y || self.y_left.is_none() {
            let b = self.visible_y_bounds(Some(Axis::Left));
            self.y_left = Some(b);
            b
        } else {
            self.y_left.unwrap_or((-1.0, 1.0))
        };
        let (yr0, yr1) = if has_right {
            if self.auto_y || self.y_right.is_none() {
                let b = self.visible_y_bounds(Some(Axis::Right));
                self.y_right = Some(b);
                b
            } else {
                self.y_right.unwrap_or((-1.0, 1.0))
            }
        } else {
            (yl0, yl1)
        };

        let resp = ui.interact(
            outer,
            ui.id().with("csv_plot_overlay"),
            Sense::click_and_drag(),
        );
        self.handle_plot_interaction(ui, &resp, inner, (yl0, yl1), (yr0, yr1), None);

        let painter = ui.painter();
        painter.rect_filled(outer, CornerRadius::ZERO, p.raised);
        painter.rect_stroke(
            outer,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.line),
            StrokeKind::Inside,
        );
        draw_grid_and_axes(
            painter,
            inner,
            self.x_min,
            self.x_max,
            (yl0, yl1),
            has_right.then_some((yr0, yr1)),
            self.show_grid,
            &p,
        );

        let clipped = painter.with_clip_rect(inner);
        let smooth = self.smooth_window;
        let line_style = self.line_style;
        let line_width = self.line_width;
        let x0 = self.x_min;
        let x1 = self.x_max;
        let width_px = inner.width().max(1.0) as usize;
        for s in &mut self.series {
            if !s.visible {
                continue;
            }
            let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) else {
                continue;
            };
            let (y0, y1) = match s.axis {
                Axis::Left => (yl0, yl1),
                Axis::Right => (yr0, yr1),
            };
            let color = s.color(dark);
            let ys = s.smoothed(smooth);
            draw_series_decimated(
                &clipped, inner, ds, ys, x0, x1, y0, y1, width_px, color, line_style, line_width,
            );
        }

        self.draw_cursors_and_hover(&clipped, inner, p);
        self.draw_box_preview(&clipped, p);

        if self.show_legend {
            self.draw_legend(painter, inner, dark, p);
        }
        if let Some(pos) = resp.hover_pos().filter(|pos| inner.contains(*pos)) {
            let x_val = px_to_val(pos.x, inner.left(), inner.right(), self.x_min, self.x_max);
            self.hover_x = Some(x_val);
            self.draw_hover_tooltip(painter, inner, pos, x_val, dark, p);
        } else if !resp.hovered() {
            self.hover_x = None;
        }
    }

    fn draw_split_plots(&mut self, ui: &mut egui::Ui, outer: Rect) {
        let p = *Palette::current(ui);
        let dark = ui.visuals().dark_mode;
        let visible_ids: Vec<u64> = self
            .series
            .iter()
            .filter(|s| s.visible)
            .map(|s| s.id)
            .collect();
        if visible_ids.is_empty() {
            ui.painter()
                .rect_filled(outer, CornerRadius::ZERO, p.raised);
            return;
        }
        let gap = 6.0;
        let n = visible_ids.len();
        let pane_h = ((outer.height() - gap * (n.saturating_sub(1)) as f32) / n as f32).max(58.0);
        let total_needed = pane_h * n as f32 + gap * (n.saturating_sub(1)) as f32;

        let mut hovered_any = false;
        let mut render_panes = |ui: &mut egui::Ui, start_y: f32, width: f32, left_x: f32| {
            for (idx, sid) in visible_ids.iter().enumerate() {
                let top = start_y + idx as f32 * (pane_h + gap);
                let pane_rect =
                    Rect::from_min_size(Pos2::new(left_x, top), Vec2::new(width, pane_h));
                let inner = Rect::from_min_max(
                    Pos2::new(pane_rect.left() + 62.0, pane_rect.top() + 8.0),
                    Pos2::new(
                        pane_rect.right() - 12.0,
                        pane_rect.bottom() - if idx + 1 == n { 22.0 } else { 8.0 },
                    ),
                );
                if inner.width() < 20.0 || inner.height() < 16.0 {
                    continue;
                }
                let Some(s_pos) = self.series.iter().position(|s| s.id == *sid) else {
                    continue;
                };
                let ds_id = self.series[s_pos].dataset_id;
                let color = self.series[s_pos].color(dark);
                let label = self.series[s_pos].label.clone();
                let smooth = self.smooth_window;
                let x0 = self.x_min;
                let x1 = self.x_max;
                let (y0, y1) = {
                    let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) else {
                        continue;
                    };
                    let ys = self.series[s_pos].smoothed(smooth);
                    let (a, b) = Self::series_y_bounds(ds, ys, x0, x1);
                    let c = 0.5 * (a + b);
                    let h = 0.5 * (b - a) * self.split_y_zoom;
                    (c - h, c + h)
                };

                let resp = ui.interact(
                    pane_rect,
                    ui.id().with(("csv_split_pane", *sid)),
                    Sense::click_and_drag(),
                );
                self.handle_plot_interaction(ui, &resp, inner, (y0, y1), (y0, y1), Some(idx));

                let painter = ui.painter();
                painter.rect_filled(pane_rect, CornerRadius::ZERO, p.raised);
                painter.rect_stroke(
                    pane_rect,
                    CornerRadius::ZERO,
                    Stroke::new(1.0_f32, p.line),
                    StrokeKind::Inside,
                );
                draw_split_grid(
                    painter,
                    inner,
                    x0,
                    x1,
                    y0,
                    y1,
                    idx + 1 == n,
                    self.show_grid,
                    &p,
                );

                let clipped = painter.with_clip_rect(inner);
                let width_px = inner.width().max(1.0) as usize;
                let line_style = self.line_style;
                let line_width = self.line_width;
                if let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) {
                    let ys = self.series[s_pos].smoothed(smooth);
                    draw_series_decimated(
                        &clipped, inner, ds, ys, x0, x1, y0, y1, width_px, color, line_style,
                        line_width,
                    );
                }

                self.draw_cursors_and_hover(&clipped, inner, p);
                if let Some(DragState::BoxSelect { pane_idx, .. }) = self.drag {
                    if pane_idx == Some(idx) {
                        self.draw_box_preview(&clipped, p);
                    }
                }
                painter.text(
                    inner.left_top() + Vec2::new(6.0, 2.0),
                    Align2::LEFT_TOP,
                    &label,
                    FontId::monospace(11.0),
                    color,
                );
                if let Some(pos) = resp.hover_pos().filter(|pos| inner.contains(*pos)) {
                    let x_val =
                        px_to_val(pos.x, inner.left(), inner.right(), self.x_min, self.x_max);
                    self.hover_x = Some(x_val);
                    hovered_any = true;
                    self.draw_hover_tooltip(painter, inner, pos, x_val, dark, p);
                }
            }
        };

        if total_needed > outer.height() + 2.0 {
            ui.scope_builder(egui::UiBuilder::new().max_rect(outer), |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("csv_split_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let (r, _) = ui.allocate_exact_size(
                            Vec2::new(outer.width() - 8.0, total_needed),
                            Sense::hover(),
                        );
                        render_panes(ui, r.top(), r.width(), r.left());
                    });
            });
        } else {
            render_panes(ui, outer.top(), outer.width(), outer.left());
        }
        if !hovered_any && !ui.rect_contains_pointer(outer) {
            self.hover_x = None;
        }
    }

    fn handle_plot_interaction(
        &mut self,
        ui: &egui::Ui,
        resp: &egui::Response,
        inner: Rect,
        yl: (f64, f64),
        yr: (f64, f64),
        pane_idx: Option<usize>,
    ) {
        if resp.double_clicked() {
            self.reset_view(true);
            return;
        }

        // 滚轮缩放：直接读取原始 MouseWheel 事件，避免被 egui 改写导致 Ctrl/Shift 失效，
        // 也避免平滑滚轮拆成多帧后重复乘固定系数导致过度灵敏。
        if resp.hovered() {
            let mut notches_x = 0.0_f64;
            let mut notches_y = 0.0_f64;
            let mut notches_xy = 0.0_f64;
            ui.input(|i| {
                for ev in &i.events {
                    if let egui::Event::MouseWheel {
                        unit,
                        delta,
                        modifiers,
                    } = *ev
                    {
                        let raw_d = if delta.y.abs() >= delta.x.abs() {
                            delta.y
                        } else {
                            delta.x
                        };
                        let n = wheel_notches(unit, raw_d);
                        if n.abs() < 1e-6 {
                            continue;
                        }
                        let ctrl = modifiers.command
                            || modifiers.ctrl
                            || i.modifiers.command
                            || i.modifiers.ctrl;
                        let shift = modifiers.shift || i.modifiers.shift;
                        if ctrl {
                            notches_xy += n;
                        } else if shift {
                            notches_y += n;
                        } else {
                            notches_x += n;
                        }
                    }
                }
            });
            let hover = resp.hover_pos().unwrap_or_else(|| inner.center());
            let zoom_x_n = notches_x + notches_xy;
            if zoom_x_n.abs() > 1e-6 {
                let factor = zoom_factor_from_notches(zoom_x_n);
                let frac = ((hover.x - inner.left()) / inner.width()).clamp(0.0, 1.0) as f64;
                let span = (self.x_max - self.x_min).max(1e-12);
                let anchor = self.x_min + frac * span;
                let new_span = self.clamp_x_span(span * factor);
                self.x_min = anchor - frac * new_span;
                self.x_max = self.x_min + new_span;
            }
            let zoom_y_n = notches_y + notches_xy;
            if zoom_y_n.abs() > 1e-6 {
                let factor = zoom_factor_from_notches(zoom_y_n);
                if pane_idx.is_none() {
                    let frac = ((inner.bottom() - hover.y) / inner.height()).clamp(0.0, 1.0) as f64;
                    self.auto_y = false;
                    let scale = |(a, b): (f64, f64)| {
                        let span = (b - a).max(1e-12);
                        let anchor = a + frac * span;
                        let ns = (span * factor).clamp(1e-12, 1e18);
                        (anchor - frac * ns, anchor - frac * ns + ns)
                    };
                    self.y_left = Some(scale(yl));
                    if self.has_right_axis() {
                        self.y_right = Some(scale(yr));
                    }
                } else {
                    self.auto_y = false;
                    self.split_y_zoom = (self.split_y_zoom * factor).clamp(1e-3, 1e3);
                }
            }
        }

        // 游标点击
        if self.mode == PlotMode::Cursor && resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos().filter(|p| inner.contains(*p)) {
                let xv = px_to_val(pos.x, inner.left(), inner.right(), self.x_min, self.x_max);
                if self.next_cursor_b {
                    self.cursor_b = Some(xv);
                } else {
                    self.cursor_a = Some(xv);
                }
                self.next_cursor_b = !self.next_cursor_b;
            }
        }

        // 开始拖拽
        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                let middle = ui.input(|i| i.pointer.button_down(egui::PointerButton::Middle));
                let shift = ui.input(|i| i.modifiers.shift);
                if self.mode == PlotMode::Pan || middle || shift {
                    self.drag = Some(DragState::Pan {
                        last: pos,
                        x_start: (self.x_min, self.x_max),
                        y_left: Some(yl),
                        y_right: Some(yr),
                    });
                } else if self.mode == PlotMode::Box {
                    self.drag = Some(DragState::BoxSelect {
                        start: pos,
                        cur: pos,
                        pane_idx,
                    });
                }
            }
        }

        // 拖拽进行中
        if resp.dragged() {
            if let Some(pos) = resp.interact_pointer_pos() {
                match self.drag.as_mut() {
                    Some(DragState::BoxSelect { cur, .. }) => {
                        *cur = pos;
                    }
                    Some(DragState::Pan {
                        last,
                        y_left,
                        y_right,
                        ..
                    }) => {
                        let dx = pos.x - last.x;
                        let dy = pos.y - last.y;
                        let x_span = self.x_max - self.x_min;
                        let shift_x = -(dx as f64 / inner.width().max(1.0) as f64) * x_span;
                        self.x_min += shift_x;
                        self.x_max += shift_x;
                        if pane_idx.is_none() && dy.abs() > 0.0 && !self.auto_y {
                            if let Some((a, b)) = *y_left {
                                let ys = b - a;
                                let sy = (dy as f64 / inner.height().max(1.0) as f64) * ys;
                                *y_left = Some((a + sy, b + sy));
                                self.y_left = *y_left;
                            }
                            if let Some((a, b)) = *y_right {
                                let ys = b - a;
                                let sy = (dy as f64 / inner.height().max(1.0) as f64) * ys;
                                *y_right = Some((a + sy, b + sy));
                                self.y_right = *y_right;
                            }
                        }
                        *last = pos;
                    }
                    _ => {}
                }
            }
        }

        // 结束拖拽
        if resp.drag_stopped() {
            if let Some(state) = self.drag.take() {
                if let DragState::BoxSelect { start, cur, .. } = state {
                    let dx = (cur.x - start.x).abs();
                    let dy = (cur.y - start.y).abs();
                    if dx >= 6.0 {
                        self.push_zoom();
                        let sx0 = px_to_val(
                            start.x.min(cur.x).clamp(inner.left(), inner.right()),
                            inner.left(),
                            inner.right(),
                            self.x_min,
                            self.x_max,
                        );
                        let sx1 = px_to_val(
                            start.x.max(cur.x).clamp(inner.left(), inner.right()),
                            inner.left(),
                            inner.right(),
                            self.x_min,
                            self.x_max,
                        );
                        if sx1 > sx0 {
                            self.x_min = sx0;
                            self.x_max = sx1;
                        }
                        if pane_idx.is_none() && dy >= 18.0 {
                            let y_top = start.y.min(cur.y).clamp(inner.top(), inner.bottom());
                            let y_bot = start.y.max(cur.y).clamp(inner.top(), inner.bottom());
                            let map_y = |(a, b): (f64, f64)| {
                                let v_hi = px_to_val(y_top, inner.bottom(), inner.top(), a, b);
                                let v_lo = px_to_val(y_bot, inner.bottom(), inner.top(), a, b);
                                (v_lo.min(v_hi), v_lo.max(v_hi))
                            };
                            self.auto_y = false;
                            self.y_left = Some(map_y(yl));
                            if self.has_right_axis() {
                                self.y_right = Some(map_y(yr));
                            }
                        }
                    }
                } else if let DragState::Pan { x_start, .. } = state {
                    let tol = (self.x_max - self.x_min).abs().max(1.0) * 1e-9;
                    if (self.x_min - x_start.0).abs() > tol {
                        self.zoom_stack.push(ZoomSnapshot {
                            x_min: x_start.0,
                            x_max: x_start.1,
                            y_left: self.y_left,
                            y_right: self.y_right,
                            split_y_zoom: self.split_y_zoom,
                            auto_y: self.auto_y,
                        });
                        if self.zoom_stack.len() > MAX_ZOOM_UNDO {
                            self.zoom_stack.remove(0);
                        }
                    }
                }
            }
        }
    }

    fn draw_cursors_and_hover(&self, painter: &egui::Painter, inner: Rect, p: Palette) {
        if let Some(hx) = self.hover_x {
            let x = val_to_px(hx, self.x_min, self.x_max, inner.left(), inner.right());
            if x >= inner.left() && x <= inner.right() {
                painter.line_segment(
                    [Pos2::new(x, inner.top()), Pos2::new(x, inner.bottom())],
                    Stroke::new(1.0_f32, p.line_strong),
                );
            }
        }
        for (val, color, label) in [
            (self.cursor_a, p.ink, "A"),
            (self.cursor_b, p.ink_muted, "B"),
        ] {
            if let Some(v) = val {
                let x = val_to_px(v, self.x_min, self.x_max, inner.left(), inner.right());
                if x >= inner.left() && x <= inner.right() {
                    painter.line_segment(
                        [Pos2::new(x, inner.top()), Pos2::new(x, inner.bottom())],
                        Stroke::new(1.5_f32, color),
                    );
                    painter.text(
                        Pos2::new(x + 3.0, inner.top() + 2.0),
                        Align2::LEFT_TOP,
                        label,
                        FontId::monospace(11.0),
                        color,
                    );
                }
            }
        }
    }

    fn draw_box_preview(&self, painter: &egui::Painter, p: Palette) {
        if let Some(DragState::BoxSelect { start, cur, .. }) = self.drag {
            let rect = Rect::from_two_pos(start, cur);
            painter.rect_filled(rect, CornerRadius::ZERO, p.ink.gamma_multiply(0.10));
            painter.rect_stroke(
                rect,
                CornerRadius::ZERO,
                Stroke::new(1.0_f32, p.ink),
                StrokeKind::Inside,
            );
        }
    }

    fn draw_legend(&self, painter: &egui::Painter, inner: Rect, dark: bool, p: Palette) {
        let vis: Vec<&CsvSeries> = self.series.iter().filter(|s| s.visible).take(12).collect();
        if vis.is_empty() {
            return;
        }
        let line_h = 16.0;
        let pad = 6.0;
        let box_w = 210.0_f32.min(inner.width() * 0.45);
        let box_h = vis.len() as f32 * line_h + pad * 2.0;
        let rect = Rect::from_min_size(
            Pos2::new(inner.right() - box_w - 8.0, inner.top() + 8.0),
            Vec2::new(box_w, box_h),
        );
        painter.rect_filled(rect, CornerRadius::ZERO, p.raised.gamma_multiply(0.95));
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.line),
            StrokeKind::Inside,
        );
        for (i, s) in vis.iter().enumerate() {
            let y = rect.top() + pad + i as f32 * line_h + line_h * 0.5;
            painter.line_segment(
                [
                    Pos2::new(rect.left() + 6.0, y),
                    Pos2::new(rect.left() + 18.0, y),
                ],
                Stroke::new(2.0_f32, s.color(dark)),
            );
            let txt = if s.axis == Axis::Right {
                format!("[R] {}", s.label)
            } else {
                s.label.clone()
            };
            painter.text(
                Pos2::new(rect.left() + 24.0, y),
                Align2::LEFT_CENTER,
                truncate_chars(&txt, 24),
                FontId::monospace(11.0),
                p.ink,
            );
        }
    }

    fn draw_hover_tooltip(
        &self,
        painter: &egui::Painter,
        inner: Rect,
        pos: Pos2,
        x_val: f64,
        dark: bool,
        p: Palette,
    ) {
        let span = (self.x_max - self.x_min).max(1e-12);
        let mut lines: Vec<(Color32, String)> =
            vec![(p.ink, format!("X = {}", fmt_x(x_val, span)))];
        for s in self.series.iter().filter(|s| s.visible).take(10) {
            if let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) {
                if let Some(idx) = nearest_index(&ds.x_arr, ds.is_monotonic_x, x_val) {
                    if let Some(&v) = s.values.get(idx) {
                        lines.push((
                            s.color(dark),
                            format!("{}: {}", truncate_chars(&s.label, 20), fmt_num(v, 5)),
                        ));
                    }
                }
            }
        }
        let line_h = 15.0;
        let w = 220.0;
        let h = lines.len() as f32 * line_h + 10.0;
        let tx = if pos.x + 14.0 + w > inner.right() {
            (pos.x - 14.0 - w).max(inner.left() + 4.0)
        } else {
            pos.x + 14.0
        };
        let ty = (pos.y + 10.0)
            .min(inner.bottom() - h - 4.0)
            .max(inner.top() + 4.0);
        let rect = Rect::from_min_size(Pos2::new(tx, ty), Vec2::new(w, h));
        painter.rect_filled(rect, CornerRadius::ZERO, p.raised.gamma_multiply(0.96));
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.line_strong),
            StrokeKind::Inside,
        );
        for (i, (c, text)) in lines.iter().enumerate() {
            painter.text(
                Pos2::new(rect.left() + 6.0, rect.top() + 5.0 + i as f32 * line_h),
                Align2::LEFT_TOP,
                text,
                FontId::monospace(11.0),
                *c,
            );
        }
    }

    fn ui_minimap(&mut self, ui: &mut egui::Ui) {
        let p = *Palette::current(ui);
        let dark = ui.visuals().dark_mode;
        let (full_lo, full_hi) = self.full_x_bounds();
        let full_span = (full_hi - full_lo).max(1e-12);
        let (rect, resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), MINIMAP_HEIGHT),
            Sense::click_and_drag(),
        );
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::ZERO, p.sunken);
        painter.rect_stroke(
            rect,
            CornerRadius::ZERO,
            Stroke::new(1.0_f32, p.line),
            StrokeKind::Inside,
        );

        let inner = rect.shrink(2.0);
        let width_px = inner.width().max(1.0) as usize;
        let clipped = painter.with_clip_rect(inner);
        for s in self.series.iter().filter(|s| s.visible).take(4) {
            if let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) {
                let (y0, y1) = Self::series_y_bounds(ds, &s.values, full_lo, full_hi);
                draw_series_decimated(
                    &clipped,
                    inner,
                    ds,
                    &s.values,
                    full_lo,
                    full_hi,
                    y0,
                    y1,
                    width_px,
                    s.color(dark).gamma_multiply(0.75),
                    LineStyle::Line,
                    1.0,
                );
            }
        }

        let sel_l = val_to_px(self.x_min, full_lo, full_hi, inner.left(), inner.right())
            .clamp(inner.left(), inner.right());
        let sel_r = val_to_px(self.x_max, full_lo, full_hi, inner.left(), inner.right())
            .clamp(inner.left(), inner.right());
        let shade = p.ink.gamma_multiply(if dark { 0.35 } else { 0.14 });
        if sel_l > inner.left() {
            painter.rect_filled(
                Rect::from_min_max(inner.left_top(), Pos2::new(sel_l, inner.bottom())),
                CornerRadius::ZERO,
                shade,
            );
        }
        if sel_r < inner.right() {
            painter.rect_filled(
                Rect::from_min_max(Pos2::new(sel_r, inner.top()), inner.right_bottom()),
                CornerRadius::ZERO,
                shade,
            );
        }
        let sel_rect = Rect::from_min_max(
            Pos2::new(sel_l, inner.top()),
            Pos2::new(sel_r, inner.bottom()),
        );
        painter.rect_stroke(
            sel_rect,
            CornerRadius::ZERO,
            Stroke::new(1.5_f32, p.ink),
            StrokeKind::Inside,
        );
        for hx in [sel_l, sel_r] {
            painter.line_segment(
                [
                    Pos2::new(hx, inner.top() + 6.0),
                    Pos2::new(hx, inner.bottom() - 6.0),
                ],
                Stroke::new(3.0_f32, p.ink),
            );
        }

        if resp.drag_started() {
            if let Some(pos) = resp.interact_pointer_pos() {
                self.push_zoom();
                if (pos.x - sel_l).abs() <= 8.0 {
                    self.drag = Some(DragState::Minimap(MinimapDrag::Left));
                } else if (pos.x - sel_r).abs() <= 8.0 {
                    self.drag = Some(DragState::Minimap(MinimapDrag::Right));
                } else if pos.x >= sel_l && pos.x <= sel_r {
                    let frac = (pos.x - sel_l) / (sel_r - sel_l).max(1.0);
                    self.drag = Some(DragState::Minimap(MinimapDrag::Move {
                        offset_frac: frac as f64,
                    }));
                } else {
                    let anchor_x = px_to_val(pos.x, inner.left(), inner.right(), full_lo, full_hi);
                    self.drag = Some(DragState::Minimap(MinimapDrag::New { anchor_x }));
                }
            }
        }
        if resp.dragged() {
            if let (Some(pos), Some(DragState::Minimap(kind))) =
                (resp.interact_pointer_pos(), self.drag.clone())
            {
                let x_ptr = px_to_val(
                    pos.x.clamp(inner.left(), inner.right()),
                    inner.left(),
                    inner.right(),
                    full_lo,
                    full_hi,
                );
                let cur_span = (self.x_max - self.x_min).max(1e-12);
                match kind {
                    MinimapDrag::Move { offset_frac } => {
                        if cur_span < full_span {
                            let lo = (x_ptr - offset_frac * cur_span)
                                .clamp(full_lo, (full_hi - cur_span).max(full_lo));
                            self.x_min = lo;
                            self.x_max = lo + cur_span;
                        }
                    }
                    MinimapDrag::Left => {
                        self.x_min = x_ptr.min(self.x_max - full_span * 1e-5).max(full_lo);
                    }
                    MinimapDrag::Right => {
                        self.x_max = x_ptr.max(self.x_min + full_span * 1e-5).min(full_hi);
                    }
                    MinimapDrag::New { anchor_x } => {
                        if (x_ptr - anchor_x).abs() > full_span * 1e-4 {
                            self.x_min = anchor_x.min(x_ptr);
                            self.x_max = anchor_x.max(x_ptr);
                        }
                    }
                }
            }
        }
        if resp.drag_stopped() {
            if matches!(self.drag, Some(DragState::Minimap(_))) {
                self.drag = None;
            }
        } else if resp.clicked() {
            if let Some(pos) = resp.interact_pointer_pos() {
                if pos.x < sel_l || pos.x > sel_r {
                    self.push_zoom();
                    let center = px_to_val(pos.x, inner.left(), inner.right(), full_lo, full_hi);
                    let cur_span = (self.x_max - self.x_min).max(1e-12);
                    let half = 0.5 * cur_span;
                    if cur_span < full_span {
                        let lo = (center - half).clamp(full_lo, (full_hi - cur_span).max(full_lo));
                        self.x_min = lo;
                        self.x_max = lo + cur_span;
                    } else {
                        self.x_min = center - half;
                        self.x_max = center + half;
                    }
                }
            }
        }
    }

    fn active_analysis_range(&self) -> Result<(f64, f64), &'static str> {
        match self.analysis_scope {
            AnalysisScope::Window => Ok((self.x_min, self.x_max)),
            AnalysisScope::Cursors => match (self.cursor_a, self.cursor_b) {
                (Some(a), Some(b)) if (b - a).abs() > 1e-12 => Ok((a.min(b), a.max(b))),
                _ => Err(tr(
                    "Set both A and B cursors first (Cursor mode / M)",
                    "请先在图中放置 A、B 两个游标（切换到游标模式或按 M）",
                )),
            },
        }
    }

    fn ui_drawer(&mut self, ui: &mut egui::Ui) {
        let range = self.active_analysis_range();
        ui.horizontal_wrapped(|ui| {
            theme::path_label(ui, "CSV / ANALYSIS");
            ui.separator();
            for (t, label) in [
                (DrawerTab::Stats, tr("Stats", "统计表")),
                (DrawerTab::Fft, tr("FFT Spectrum", "FFT 频谱")),
                (DrawerTab::Step, tr("Step Response", "阶跃响应")),
                (DrawerTab::Diff, tr("Diff / Math", "两线求差")),
                (DrawerTab::Raw, tr("Raw Data", "数据预览")),
            ] {
                ui.selectable_value(&mut self.drawer_tab, t, label);
            }
            if matches!(
                self.drawer_tab,
                DrawerTab::Stats | DrawerTab::Fft | DrawerTab::Step
            ) {
                ui.separator();
                ui.selectable_value(
                    &mut self.analysis_scope,
                    AnalysisScope::Window,
                    tr("Window", "当前窗口"),
                );
                ui.selectable_value(
                    &mut self.analysis_scope,
                    AnalysisScope::Cursors,
                    tr("A–B Cursors", "A–B 游标"),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").clicked() {
                    self.drawer_open = false;
                }
                let (rx0, rx1, prefix) = match (self.analysis_scope, range) {
                    (AnalysisScope::Cursors, Ok((a, b))) => (a, b, "A–B"),
                    _ => (self.x_min, self.x_max, "X"),
                };
                let span = (rx1 - rx0).max(1e-12);
                ui.label(
                    RichText::new(format!(
                        "{prefix}: [{} .. {}]  Δ={}",
                        fmt_x(rx0, span),
                        fmt_x(rx1, span),
                        fmt_x(span, span)
                    ))
                    .monospace()
                    .weak()
                    .small(),
                );
            });
        });
        ui.separator();
        match self.drawer_tab {
            DrawerTab::Stats => self.ui_stats_tab(ui, range),
            DrawerTab::Fft => self.ui_fft_tab(ui, range),
            DrawerTab::Step => self.ui_step_tab(ui, range),
            DrawerTab::Diff => self.ui_diff_tab(ui),
            DrawerTab::Raw => self.ui_raw_tab(ui),
        }
    }

    fn ui_diff_tab(&mut self, ui: &mut egui::Ui) {
        let dark = ui.visuals().dark_mode;
        let opts: Vec<(u64, u64, String)> = self
            .series
            .iter()
            .map(|s| (s.id, s.dataset_id, s.label.clone()))
            .collect();
        if opts.len() < 2 {
            ui.label(
                RichText::new(tr(
                    "Load a file with at least 2 numeric series to compute differences",
                    "至少需要 2 条数值曲线才能进行两线求差/运算",
                ))
                .weak()
                .small(),
            );
            return;
        }
        if self
            .diff_a_id
            .is_none_or(|id| !opts.iter().any(|(sid, _, _)| *sid == id))
        {
            self.diff_a_id = Some(opts[0].0);
        }
        let a_ds = self
            .diff_a_id
            .and_then(|id| opts.iter().find(|(sid, _, _)| *sid == id))
            .map(|(_, ds_id, _)| *ds_id);
        if self.diff_b_id.is_none_or(|id| {
            !opts
                .iter()
                .any(|(sid, ds_id, _)| *sid == id && a_ds.is_none_or(|d| *ds_id == d))
        }) {
            self.diff_b_id = opts
                .iter()
                .find(|(sid, ds_id, _)| {
                    Some(*sid) != self.diff_a_id && a_ds.is_none_or(|d| *ds_id == d)
                })
                .or_else(|| opts.first())
                .map(|(sid, _, _)| *sid);
        }
        let mut add_req = None;
        let mut quick = false;
        ui.horizontal_wrapped(|ui| {
            let label_of = |id: Option<u64>| {
                id.and_then(|x| opts.iter().find(|(sid, _, _)| *sid == x))
                    .map_or("-", |(_, _, l)| l.as_str())
            };
            egui::ComboBox::from_id_salt("csv_diff_a")
                .selected_text(truncate_chars(label_of(self.diff_a_id), 26))
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (sid, _, label) in &opts {
                        ui.selectable_value(&mut self.diff_a_id, Some(*sid), label);
                    }
                });
            egui::ComboBox::from_id_salt("csv_diff_op")
                .selected_text(self.diff_op.symbol())
                .width(74.0)
                .show_ui(ui, |ui| {
                    for op in MathOp::ALL {
                        ui.selectable_value(&mut self.diff_op, op, op.symbol());
                    }
                });
            egui::ComboBox::from_id_salt("csv_diff_b")
                .selected_text(truncate_chars(label_of(self.diff_b_id), 26))
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (sid, ds_id, label) in &opts {
                        if a_ds.is_none_or(|d| *ds_id == d) {
                            ui.selectable_value(&mut self.diff_b_id, Some(*sid), label);
                        }
                    }
                });
            if ui.button(tr("Add", "添加")).clicked() {
                if let (Some(a), Some(b)) = (self.diff_a_id, self.diff_b_id) {
                    add_req = Some((a, b, self.diff_op));
                }
            }
            if ui
                .button(tr("Quick Δ (1st two)", "前两可见线求差"))
                .clicked()
            {
                quick = true;
            }
        });
        if let Some((a, b, op)) = add_req {
            self.add_diff_pair(a, b, op);
        }
        if quick {
            self.add_quick_diff();
        }
        if let Some(err) = &self.diff_error {
            ui.label(RichText::new(err).small().color(Palette::current(ui).fail));
        }
        ui.add_space(4.0);
        let mut remove_id = None;
        let mut axis_changed = false;
        egui::ScrollArea::vertical()
            .id_salt("csv_diff_list")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let mut any = false;
                for s in &mut self.series {
                    if s.formula.is_none() {
                        continue;
                    }
                    any = true;
                    let c = s.color(dark);
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut s.visible, "");
                        let (r, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                        ui.painter().rect_filled(r, CornerRadius::ZERO, c);
                        ui.label(RichText::new(&s.label).small());
                        let ax_text = match s.axis {
                            Axis::Left => "L",
                            Axis::Right => "R",
                        };
                        if ui
                            .selectable_label(s.axis == Axis::Right, ax_text)
                            .on_hover_text(tr("Toggle Left / Right Y axis", "切换左 / 右 Y 轴"))
                            .clicked()
                        {
                            s.axis = match s.axis {
                                Axis::Left => Axis::Right,
                                Axis::Right => Axis::Left,
                            };
                            axis_changed = true;
                        }
                        if ui.small_button("×").clicked() {
                            remove_id = Some(s.id);
                        }
                    });
                }
                if !any {
                    ui.label(
                        RichText::new(tr(
                            "No derived curves yet. Select A / operator / B above and click Add.",
                            "暂无求差/公式曲线。在上方选择 A、运算、B 后点击“添加”。",
                        ))
                        .weak()
                        .small(),
                    );
                }
            });
        if axis_changed {
            self.y_left = None;
            self.y_right = None;
        }
        if let Some(id) = remove_id {
            self.series.retain(|s| s.id != id);
            self.prune_series_refs();
            self.fft_cache = None;
        }
    }

    fn ui_stats_tab(&mut self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        let dark = ui.visuals().dark_mode;
        let smooth = self.smooth_window;
        egui::ScrollArea::both()
            .id_salt("csv_stats_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("csv_stats_grid")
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
                        for s in &mut self.series {
                            if !s.visible {
                                continue;
                            }
                            let color = s.color(dark);
                            let label = s.label.clone();
                            let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id)
                            else {
                                continue;
                            };
                            let ys = s.smoothed(smooth);
                            if let Some(st) = compute_stats(ds, ys, x0, x1) {
                                ui.label(RichText::new(label).small().color(color));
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
            });
    }

    fn ui_fft_tab(&mut self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        let p = *Palette::current(ui);
        let dark = ui.visuals().dark_mode;
        if self
            .fft_series_id
            .is_none_or(|id| !self.series.iter().any(|s| s.id == id))
        {
            self.fft_series_id = self
                .series
                .iter()
                .find(|s| s.visible)
                .or_else(|| self.series.first())
                .map(|s| s.id);
        }
        let mut selected = self.fft_series_id;
        ui.horizontal(|ui| {
            let cur_name = selected
                .and_then(|id| self.series.iter().find(|s| s.id == id))
                .map_or("-", |s| s.label.as_str());
            egui::ComboBox::from_id_salt("csv_fft_series")
                .selected_text(truncate_chars(cur_name, 32))
                .width(220.0)
                .show_ui(ui, |ui| {
                    for s in &self.series {
                        ui.selectable_value(&mut selected, Some(s.id), &s.label);
                    }
                });
            ui.selectable_value(&mut self.fft_db, false, tr("Linear", "线性幅值"));
            ui.selectable_value(&mut self.fft_db, true, "dB");
        });
        self.fft_series_id = selected;
        let Some(sid) = selected else {
            return;
        };

        let smooth = self.smooth_window;
        let cache_ok = self.fft_cache.as_ref().is_some_and(|c| {
            c.series_id == sid
                && c.x0_bits == x0.to_bits()
                && c.x1_bits == x1.to_bits()
                && c.smooth == smooth
        });
        if !cache_ok {
            if let Some(s_pos) = self.series.iter().position(|s| s.id == sid) {
                let ds_id = self.series[s_pos].dataset_id;
                if let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) {
                    let ys = self.series[s_pos].smoothed(smooth);
                    let res = compute_window_fft(ds, ys, x0, x1);
                    self.fft_cache = Some(FftCache {
                        series_id: sid,
                        x0_bits: x0.to_bits(),
                        x1_bits: x1.to_bits(),
                        smooth,
                        result: res,
                    });
                }
            }
        }
        let color = self
            .series
            .iter()
            .find(|s| s.id == sid)
            .map_or(p.ink, |s| s.color(dark));
        let Some(cache) = &self.fft_cache else {
            return;
        };
        let fft = match &cache.result {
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
                if self.fft_db {
                    format!("{:.1} dB", 20.0 * fft.peak_amp.max(1e-12).log10())
                } else {
                    fmt_num(fft.peak_amp, 4)
                }
            ))
            .monospace()
            .small(),
        );

        let avail = ui.available_size();
        let h = avail.y.max(70.0);
        let (rect, resp) = ui.allocate_exact_size(Vec2::new(avail.x, h), Sense::hover());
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

        let vals: Vec<f64> = if self.fft_db {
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
        let (y0, y1) = if !self.fft_db {
            if !y1.is_finite() || y1 <= 0.0 {
                (0.0, 1.0)
            } else {
                (0.0, y1 * 1.08)
            }
        } else {
            pad_y_bounds(y0, y1)
        };
        draw_split_grid(painter, inner, 0.0, fft.f_max, y0, y1, true, true, &p);

        let clipped = painter.with_clip_rect(inner);
        let width_px = inner.width().max(1.0) as usize;
        let pts_per_px = (fft.freqs.len() / width_px.max(1)).max(1);
        let mut pts = Vec::with_capacity(fft.freqs.len().min(width_px * 2) + 2);
        if pts_per_px <= 1 {
            for (f, v) in fft.freqs.iter().zip(vals.iter()) {
                pts.push(Pos2::new(
                    val_to_px(*f, 0.0, fft.f_max, inner.left(), inner.right()),
                    val_to_px(*v, y0, y1, inner.bottom(), inner.top()),
                ));
            }
        } else {
            let mut i = 0usize;
            while i < fft.freqs.len() {
                let end = (i + pts_per_px).min(fft.freqs.len());
                let mut best_i = i;
                let mut best_v = f64::NEG_INFINITY;
                for (k, &v) in vals[i..end].iter().enumerate() {
                    if v > best_v {
                        best_v = v;
                        best_i = i + k;
                    }
                }
                pts.push(Pos2::new(
                    val_to_px(
                        fft.freqs[best_i],
                        0.0,
                        fft.f_max,
                        inner.left(),
                        inner.right(),
                    ),
                    val_to_px(vals[best_i], y0, y1, inner.bottom(), inner.top()),
                ));
                i = end;
            }
        }
        clipped.add(egui::Shape::line(pts, Stroke::new(1.5_f32, color)));

        let px_peak = val_to_px(fft.peak_freq, 0.0, fft.f_max, inner.left(), inner.right());
        clipped.line_segment(
            [
                Pos2::new(px_peak, inner.top()),
                Pos2::new(px_peak, inner.bottom()),
            ],
            Stroke::new(1.0_f32, p.ink),
        );
        let hovering = resp.hover_pos().filter(|pos| inner.contains(*pos));
        if hovering.is_none() {
            let (pk_x, pk_align) = if px_peak + 24.0 > inner.right() {
                (px_peak - 3.0, Align2::RIGHT_TOP)
            } else {
                (px_peak + 3.0, Align2::LEFT_TOP)
            };
            clipped.text(
                Pos2::new(pk_x, inner.top() + 2.0),
                pk_align,
                "PK",
                FontId::monospace(10.0),
                p.ink,
            );
        }
        if let Some(pos) = hovering {
            let f_val = px_to_val(pos.x, inner.left(), inner.right(), 0.0, fft.f_max);
            if let Some(idx) = nearest_index(&fft.freqs, true, f_val) {
                let f_exact = fft.freqs[idx];
                let v_exact = vals[idx];
                clipped.line_segment(
                    [
                        Pos2::new(pos.x, inner.top()),
                        Pos2::new(pos.x, inner.bottom()),
                    ],
                    Stroke::new(1.0_f32, p.line_strong),
                );
                let unit = if self.fft_db { " dB" } else { "" };
                painter.text(
                    Pos2::new(inner.right() - 6.0, inner.top() + 4.0),
                    Align2::RIGHT_TOP,
                    format!("{} Hz : {}{unit}", fmt_num(f_exact, 5), fmt_num(v_exact, 4)),
                    FontId::monospace(11.0),
                    p.ink,
                );
            }
        }
    }

    fn ui_step_tab(&mut self, ui: &mut egui::Ui, range: Result<(f64, f64), &'static str>) {
        let (x0, x1) = match range {
            Ok(r) => r,
            Err(hint) => {
                ui.label(RichText::new(hint).weak().small());
                return;
            }
        };
        if self.series.is_empty() {
            ui.label(
                RichText::new(tr("No numeric series loaded", "暂无可用曲线"))
                    .weak()
                    .small(),
            );
            return;
        }
        if self
            .step_series_id
            .is_none_or(|id| !self.series.iter().any(|s| s.id == id))
        {
            self.step_series_id = self
                .series
                .iter()
                .find(|s| s.visible)
                .or_else(|| self.series.first())
                .map(|s| s.id);
        }
        let mut sel = self.step_series_id;
        let mut ref_sel = self.step_ref_id;
        let opts: Vec<(u64, String)> = self
            .series
            .iter()
            .map(|s| (s.id, s.label.clone()))
            .collect();
        ui.horizontal_wrapped(|ui| {
            let cur_name = sel
                .and_then(|id| opts.iter().find(|(sid, _)| *sid == id))
                .map_or("-", |(_, l)| l.as_str());
            ui.label(RichText::new(tr("Signal", "曲线")).small());
            egui::ComboBox::from_id_salt("csv_step_series")
                .selected_text(truncate_chars(cur_name, 26))
                .width(190.0)
                .show_ui(ui, |ui| {
                    for (sid, label) in &opts {
                        ui.selectable_value(&mut sel, Some(*sid), label);
                    }
                });
            ui.separator();
            let ref_name = ref_sel
                .and_then(|id| opts.iter().find(|(sid, _)| *sid == id))
                .map_or(tr("None", "无"), |(_, l)| l.as_str());
            ui.label(RichText::new(tr("Ref curve", "参考曲线")).small());
            egui::ComboBox::from_id_salt("csv_step_ref")
                .selected_text(truncate_chars(ref_name, 22))
                .width(150.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut ref_sel, None, tr("None", "无"));
                    for (sid, label) in &opts {
                        ui.selectable_value(&mut ref_sel, Some(*sid), label);
                    }
                });
            ui.label(RichText::new(tr("Target", "目标值")).small());
            ui.add(
                egui::TextEdit::singleline(&mut self.step_target_text)
                    .hint_text(tr("optional", "可选"))
                    .desired_width(72.0),
            );
            ui.separator();
            ui.selectable_value(&mut self.step_settle_pct, 0.02, "±2%");
            ui.selectable_value(&mut self.step_settle_pct, 0.05, "±5%");
        });
        self.step_series_id = sel;
        self.step_ref_id = ref_sel;

        let Some(sid) = sel else {
            return;
        };
        let smooth = self.smooth_window;
        let (xs, ys) = {
            let Some(s_pos) = self.series.iter().position(|s| s.id == sid) else {
                return;
            };
            let ds_id = self.series[s_pos].dataset_id;
            let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) else {
                return;
            };
            let (i0, i1) = ds.range_indices(x0, x1);
            let vals = self.series[s_pos].smoothed(smooth);
            let mut xs = Vec::new();
            let mut ys = Vec::new();
            for i in i0..=i1 {
                let x = ds.x_arr[i];
                if ds.is_monotonic_x && (x < x0 || x > x1) {
                    continue;
                }
                if x.is_finite() && vals[i].is_finite() {
                    xs.push(x);
                    ys.push(vals[i]);
                }
            }
            (xs, ys)
        };

        let target_opt = if !self.step_target_text.trim().is_empty() {
            match self.step_target_text.trim().parse::<f64>() {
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
            self.series.iter().position(|s| s.id == rid).and_then(|rp| {
                let ds_id = self.series[rp].dataset_id;
                let ds = self.datasets.iter().find(|d| d.id == ds_id)?;
                compute_stats(ds, &self.series[rp].values, x0, x1).map(|st| st.last)
            })
        } else {
            None
        };

        let res = match compute_step_response(&xs, &ys, target_opt, self.step_settle_pct) {
            Ok(r) => r,
            Err(e) => {
                theme::fail(ui, e);
                return;
            }
        };
        let p = Palette::current(ui);
        let span = (res.t_end - res.t_start).max(1e-12);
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
            .id_salt("csv_step_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                egui::Grid::new("csv_step_grid")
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
                        "{} {} · [{}, {}] (Δ={})",
                        tr("Samples:", "有效点数:"),
                        res.count,
                        fmt_x(res.t_start, span),
                        fmt_x(res.t_end, span),
                        fmt_x(span, span)
                    ))
                    .monospace()
                    .weak()
                    .small(),
                );
            });
    }

    fn ui_raw_tab(&mut self, ui: &mut egui::Ui) {
        if self.datasets.len() > 1 {
            ui.horizontal(|ui| {
                let cur = self
                    .raw_dataset_id
                    .and_then(|id| self.dataset_by_id(id))
                    .map_or("-", |d| d.name.as_str());
                egui::ComboBox::from_id_salt("csv_raw_ds")
                    .selected_text(truncate_chars(cur, 32))
                    .show_ui(ui, |ui| {
                        for d in &self.datasets {
                            ui.selectable_value(&mut self.raw_dataset_id, Some(d.id), &d.name);
                        }
                    });
            });
        }
        let Some(ds_id) = self
            .raw_dataset_id
            .or_else(|| self.datasets.first().map(|d| d.id))
        else {
            return;
        };
        let Some(ds) = self.datasets.iter().find(|d| d.id == ds_id) else {
            return;
        };
        let (i0, i1) = ds.range_indices(self.x_min, self.x_max);
        let total = if ds.rows == 0 { 0 } else { i1 - i0 + 1 };
        let col_count = ds.columns.len();
        let col_w = 112.0;

        egui::ScrollArea::horizontal()
            .id_salt("csv_raw_hscroll")
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [68.0, 18.0],
                        egui::Label::new(RichText::new("#").strong().small()),
                    );
                    for c in &ds.columns[..col_count] {
                        ui.add_sized(
                            [col_w, 18.0],
                            egui::Label::new(RichText::new(&c.short_name).strong().small())
                                .truncate(),
                        )
                        .on_hover_text(&c.name);
                    }
                });
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt("csv_raw_vscroll")
                    .auto_shrink([false, false])
                    .show_rows(ui, 18.0, total, |ui, range| {
                        for r in range {
                            let idx = i0 + r;
                            ui.horizontal(|ui| {
                                ui.add_sized(
                                    [68.0, 18.0],
                                    egui::Label::new(
                                        RichText::new(idx.to_string()).monospace().weak().small(),
                                    ),
                                );
                                for c in &ds.columns[..col_count] {
                                    let v = c.values[idx];
                                    ui.add_sized(
                                        [col_w, 18.0],
                                        egui::Label::new(
                                            RichText::new(fmt_num(v, 5)).monospace().small(),
                                        ),
                                    );
                                }
                            });
                        }
                    });
            });
    }

    fn ui_drop_overlay(&self, ctx: &egui::Context) {
        let hovering = ctx.input(|i| {
            i.raw
                .hovered_files
                .iter()
                .any(|f| f.path.as_ref().is_none_or(|p| is_csv_file(p)))
        });
        if !hovering {
            return;
        }
        let rect = ctx.content_rect();
        let p = Palette::of(ctx.theme());
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("csv_drop_overlay"),
        ));
        painter.rect_filled(rect, CornerRadius::ZERO, p.paper.gamma_multiply(0.92));
        painter.rect_stroke(
            rect.shrink(16.0),
            CornerRadius::ZERO,
            Stroke::new(2.0_f32, p.ink),
            StrokeKind::Inside,
        );
        painter.text(
            rect.center() - Vec2::new(0.0, 22.0),
            Align2::CENTER_CENTER,
            "CSV / DROP",
            FontId::monospace(12.0),
            p.ink_muted,
        );
        painter.text(
            rect.center() + Vec2::new(0.0, 6.0),
            Align2::CENTER_CENTER,
            tr(
                "Drop CSV / TSV / TXT / LOG file to open",
                "松开以打开 CSV / TSV / TXT / LOG 文件",
            ),
            FontId::proportional(20.0),
            p.ink,
        );
    }

    fn export_svg_dialog(&mut self, dark: bool) {
        let Some(path) = rfd::FileDialog::new()
            .add_filter("SVG", &["svg"])
            .set_file_name("xrdap_waveform.svg")
            .save_file()
        else {
            return;
        };
        let w = self.last_plot_size.x.clamp(640.0, 2400.0) as usize;
        let h = self.last_plot_size.y.clamp(360.0, 1400.0) as usize;
        let svg = self.export_svg(w, h, dark);
        match std::fs::write(&path, svg) {
            Ok(()) => {
                self.error_msg = None;
                self.status_msg = Some(trf!("Saved SVG to {}", "已导出 SVG：{}", path.display()));
            }
            Err(e) => {
                self.error_msg = Some(trf!("Export SVG failed: {e}", "导出 SVG 失败：{e}"));
            }
        }
    }

    fn export_window_csv_dialog(&mut self) {
        let Some(ds_id) = self
            .series
            .iter()
            .find(|s| s.visible)
            .map(|s| s.dataset_id)
            .or_else(|| self.datasets.first().map(|d| d.id))
        else {
            return;
        };
        let Some(path) = rfd::FileDialog::new()
            .add_filter("CSV", &["csv"])
            .set_file_name("xrdap_window.csv")
            .save_file()
        else {
            return;
        };
        match self.export_window_csv(ds_id) {
            Ok(csv) => match std::fs::write(&path, csv) {
                Ok(()) => {
                    self.error_msg = None;
                    self.status_msg = Some(trf!(
                        "Saved window CSV to {}",
                        "已导出窗口 CSV：{}",
                        path.display()
                    ));
                }
                Err(e) => {
                    self.error_msg = Some(trf!("Export CSV failed: {e}", "导出 CSV 失败：{e}"));
                }
            },
            Err(e) => self.error_msg = Some(e),
        }
    }

    /// 生成当前视图的独立 SVG 文本。
    pub fn export_svg(&mut self, width: usize, height: usize, dark: bool) -> String {
        let has_right = self.has_right_axis();
        let left_m = 68.0_f64;
        let right_m = if has_right { 68.0 } else { 20.0 };
        let top_m = 20.0_f64;
        let bot_m = 32.0_f64;
        let pw = (width as f64 - left_m - right_m).max(100.0);
        let ph = (height as f64 - top_m - bot_m).max(100.0);
        let (yl0, yl1) = self.visible_y_bounds(Some(Axis::Left));
        let (yr0, yr1) = if has_right {
            self.visible_y_bounds(Some(Axis::Right))
        } else {
            (yl0, yl1)
        };
        let x0 = self.x_min;
        let x1 = self.x_max;
        let bg = if dark { "#151816" } else { "#ffffff" };
        let grid = if dark { "#2a2e2c" } else { "#d3d6d3" };
        let ink = if dark { "#e6e8e6" } else { "#111312" };
        let muted = if dark { "#a3a9a5" } else { "#4d524f" };

        let mut out = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width}\" height=\"{height}\" viewBox=\"0 0 {width} {height}\">\n\
             <rect width=\"100%\" height=\"100%\" fill=\"{bg}\"/>\n\
             <defs><clipPath id=\"plot-clip\"><rect x=\"{left_m:.1}\" y=\"{top_m:.1}\" width=\"{pw:.1}\" height=\"{ph:.1}\"/></clipPath></defs>\n"
        );
        let span_x = (x1 - x0).max(1e-12);
        let grid_line_x = if self.show_grid {
            format!(" stroke=\"{grid}\" stroke-width=\"1\"")
        } else {
            String::new()
        };
        for t in nice_ticks(x0, x1, ((pw / 110.0).floor() as usize).clamp(2, 8)) {
            let px = left_m + (t - x0) / span_x * pw;
            if self.show_grid {
                out.push_str(&format!(
                    "<line x1=\"{px:.1}\" y1=\"{top_m:.1}\" x2=\"{px:.1}\" y2=\"{:.1}\"{grid_line_x}/>\n",
                    top_m + ph
                ));
            }
            out.push_str(&format!(
                "<text x=\"{px:.1}\" y=\"{:.1}\" font-family=\"monospace\" font-size=\"11\" fill=\"{muted}\" text-anchor=\"middle\">{}</text>\n",
                top_m + ph + 16.0,
                xml_escape(&fmt_x(t, span_x))
            ));
        }
        let span_yl = (yl1 - yl0).max(1e-12);
        for t in nice_ticks(yl0, yl1, 6) {
            let py = top_m + ph - (t - yl0) / span_yl * ph;
            if self.show_grid {
                out.push_str(&format!(
                    "<line x1=\"{left_m:.1}\" y1=\"{py:.1}\" x2=\"{:.1}\" y2=\"{py:.1}\"{grid_line_x}/>\n",
                    left_m + pw
                ));
            }
            out.push_str(&format!(
                "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"monospace\" font-size=\"11\" fill=\"{muted}\" text-anchor=\"end\">{}</text>\n",
                left_m - 6.0,
                py + 4.0,
                xml_escape(&fmt_num(t, 4))
            ));
        }
        if has_right {
            let span_yr = (yr1 - yr0).max(1e-12);
            for t in nice_ticks(yr0, yr1, 6) {
                let py = top_m + ph - (t - yr0) / span_yr * ph;
                out.push_str(&format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"monospace\" font-size=\"11\" fill=\"{muted}\" text-anchor=\"start\">{}</text>\n",
                    left_m + pw + 6.0,
                    py + 4.0,
                    xml_escape(&fmt_num(t, 4))
                ));
            }
        }
        out.push_str(&format!(
            "<rect x=\"{left_m:.1}\" y=\"{top_m:.1}\" width=\"{pw:.1}\" height=\"{ph:.1}\" fill=\"none\" stroke=\"{muted}\" stroke-width=\"1\"/>\n\
             <g clip-path=\"url(#plot-clip)\">\n"
        ));

        let smooth = self.smooth_window;
        let sw = self.line_width;
        for s in &mut self.series {
            if !s.visible {
                continue;
            }
            let Some(ds) = self.datasets.iter().find(|d| d.id == s.dataset_id) else {
                continue;
            };
            let (y0, y1) = match s.axis {
                Axis::Left => (yl0, yl1),
                Axis::Right => (yr0, yr1),
            };
            let sy = (y1 - y0).max(1e-12);
            let color = color_hex(s.color(dark));
            let ys = s.smoothed(smooth);
            let (runs, _) =
                decimate_envelope(&ds.x_arr, ys, ds.is_monotonic_x, x0, x1, pw as usize);
            for run in runs {
                if run.is_empty() {
                    continue;
                }
                if self.line_style == LineStyle::Scatter {
                    let r = (sw + 0.8).max(2.0);
                    for (vx, vy) in run {
                        let px = left_m + (vx - x0) / span_x * pw;
                        let py = top_m + ph - (vy - y0) / sy * ph;
                        out.push_str(&format!(
                            "<circle cx=\"{px:.2}\" cy=\"{py:.2}\" r=\"{r:.1}\" fill=\"{color}\"/>\n"
                        ));
                    }
                    continue;
                }
                if run.len() < 2 {
                    continue;
                }
                let mut pts = String::new();
                let mut prev_py = None;
                for (vx, vy) in run {
                    let px = left_m + (vx - x0) / span_x * pw;
                    let py = top_m + ph - (vy - y0) / sy * ph;
                    if self.line_style == LineStyle::Step {
                        if let Some(pp) = prev_py {
                            pts.push_str(&format!("{px:.2},{pp:.2} "));
                        }
                    }
                    pts.push_str(&format!("{px:.2},{py:.2} "));
                    prev_py = Some(py);
                }
                out.push_str(&format!(
                    "<polyline fill=\"none\" stroke=\"{color}\" stroke-width=\"{sw:.1}\" points=\"{}\"/>\n",
                    pts.trim_end()
                ));
            }
        }
        for (cur, col) in [(self.cursor_a, ink), (self.cursor_b, muted)] {
            if let Some(c) = cur {
                let px = left_m + (c - x0) / span_x * pw;
                out.push_str(&format!(
                    "<line x1=\"{px:.1}\" y1=\"{top_m:.1}\" x2=\"{px:.1}\" y2=\"{:.1}\" stroke=\"{col}\" stroke-width=\"1.5\"/>\n",
                    top_m + ph
                ));
            }
        }
        out.push_str("</g>\n");

        // 图例
        let mut ly = top_m + 14.0;
        for s in self.series.iter().filter(|s| s.visible).take(12) {
            let color = color_hex(s.color(dark));
            out.push_str(&format!(
                "<line x1=\"{:.1}\" y1=\"{ly:.1}\" x2=\"{:.1}\" y2=\"{ly:.1}\" stroke=\"{color}\" stroke-width=\"2\"/>\n\
                 <text x=\"{:.1}\" y=\"{:.1}\" font-family=\"monospace\" font-size=\"11\" fill=\"{ink}\">{}</text>\n",
                left_m + 10.0,
                left_m + 24.0,
                left_m + 28.0,
                ly + 4.0,
                xml_escape(&s.label)
            ));
            ly += 16.0;
        }
        out.push_str("</svg>\n");
        out
    }

    /// 导出当前缩放窗口 `[x_min, x_max]` 内指定数据集的 X 列与所有可见曲线（含公式列）为 CSV。
    pub fn export_window_csv(&self, ds_id: u64) -> Result<String, String> {
        let ds = self
            .dataset_by_id(ds_id)
            .ok_or_else(|| tr("Dataset not found", "未找到数据集").to_string())?;
        let cols: Vec<&CsvSeries> = self
            .series
            .iter()
            .filter(|s| s.visible && s.dataset_id == ds_id)
            .collect();
        if cols.is_empty() {
            return Err(tr("No visible series for this file", "该文件没有可见曲线").into());
        }
        let x_name = ds
            .x_col
            .and_then(|ci| ds.columns.get(ci))
            .map_or("index", |c| c.name.as_str());
        let mut out = String::new();
        out.push_str(&csv_quote(x_name));
        for s in &cols {
            out.push(',');
            out.push_str(&csv_quote(&s.full_name));
        }
        out.push('\n');

        let (i0, i1) = ds.range_indices(self.x_min, self.x_max);
        for i in i0..=i1 {
            let x = ds.x_arr[i];
            if ds.is_monotonic_x && (x < self.x_min || x > self.x_max) {
                continue;
            }
            out.push_str(&format!("{x}"));
            for s in &cols {
                out.push(',');
                let v = s.values[i];
                if v.is_finite() {
                    out.push_str(&format!("{v}"));
                }
            }
            out.push('\n');
        }
        Ok(out)
    }
}

/// 像素列 min/max 包络抽稀算法：保留尖峰与 NaN 断线，返回分段折线与是否应绘制单点标记。
pub fn decimate_envelope(
    x_arr: &[f64],
    y_arr: &[f64],
    mono: bool,
    x0: f64,
    x1: f64,
    width_px: usize,
) -> (Vec<Vec<(f64, f64)>>, bool) {
    let n = x_arr.len().min(y_arr.len());
    if n == 0 {
        return (Vec::new(), false);
    }
    let (i0, i1) = if mono {
        let lo = lower_bound(&x_arr[..n], x0).saturating_sub(1);
        let hi = lower_bound(&x_arr[..n], x1).min(n - 1);
        (lo, hi.max(lo))
    } else {
        (0, n - 1)
    };
    let count = i1 - i0 + 1;
    let w = width_px.max(1);
    let draw_dots = count <= w / 3;
    let mut runs: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut cur: Vec<(f64, f64)> = Vec::new();

    if !mono || count <= w * 3 {
        for i in i0..=i1 {
            let (x, y) = (x_arr[i], y_arr[i]);
            if x.is_finite() && y.is_finite() {
                cur.push((x, y));
            } else if !cur.is_empty() {
                runs.push(std::mem::take(&mut cur));
            }
        }
        if !cur.is_empty() {
            runs.push(cur);
        }
        return (runs, draw_dots);
    }

    let span = (x1 - x0).max(1e-12);
    let mut cur_bin: Option<i64> = None;
    let mut first = (0.0, 0.0, 0usize);
    let mut last = (0.0, 0.0, 0usize);
    let mut min_pt = (0.0, f64::INFINITY, 0usize);
    let mut max_pt = (0.0, f64::NEG_INFINITY, 0usize);
    let flush = |cur: &mut Vec<(f64, f64)>,
                 first: (f64, f64, usize),
                 min_pt: (f64, f64, usize),
                 max_pt: (f64, f64, usize),
                 last: (f64, f64, usize)| {
        let mut pts = [first, min_pt, max_pt, last];
        pts.sort_by_key(|p| p.2);
        let mut prev_idx: Option<usize> = None;
        for (px, py, idx) in pts {
            if prev_idx != Some(idx) {
                cur.push((px, py));
                prev_idx = Some(idx);
            }
        }
    };

    for i in i0..=i1 {
        let (x, y) = (x_arr[i], y_arr[i]);
        if !x.is_finite() || !y.is_finite() {
            if cur_bin.take().is_some() {
                flush(&mut cur, first, min_pt, max_pt, last);
            }
            if !cur.is_empty() {
                runs.push(std::mem::take(&mut cur));
            }
            continue;
        }
        let bin = (((x - x0) / span) * w as f64).floor() as i64;
        if cur_bin == Some(bin) {
            last = (x, y, i);
            if y < min_pt.1 {
                min_pt = (x, y, i);
            }
            if y > max_pt.1 {
                max_pt = (x, y, i);
            }
        } else {
            if cur_bin.is_some() {
                flush(&mut cur, first, min_pt, max_pt, last);
            }
            cur_bin = Some(bin);
            first = (x, y, i);
            last = (x, y, i);
            min_pt = (x, y, i);
            max_pt = (x, y, i);
        }
    }
    if cur_bin.is_some() {
        flush(&mut cur, first, min_pt, max_pt, last);
    }
    if !cur.is_empty() {
        runs.push(cur);
    }
    (runs, false)
}

#[allow(clippy::too_many_arguments)]
fn draw_series_decimated(
    painter: &egui::Painter,
    inner: Rect,
    ds: &Dataset,
    ys: &[f64],
    x0: f64,
    x1: f64,
    y0: f64,
    y1: f64,
    width_px: usize,
    color: Color32,
    style: LineStyle,
    width: f32,
) {
    let (runs, draw_dots) = decimate_envelope(&ds.x_arr, ys, ds.is_monotonic_x, x0, x1, width_px);
    let stroke = Stroke::new(width, color);
    for run in runs {
        if run.is_empty() {
            continue;
        }
        if style == LineStyle::Scatter {
            for (vx, vy) in run {
                let p = Pos2::new(
                    val_to_px(vx, x0, x1, inner.left(), inner.right()),
                    val_to_px(vy, y0, y1, inner.bottom(), inner.top()),
                );
                painter.circle_filled(p, (width + 1.0).max(2.0), color);
            }
            continue;
        }
        let mut pts: Vec<Pos2> = Vec::with_capacity(if style == LineStyle::Step {
            run.len() * 2
        } else {
            run.len()
        });
        let mut prev: Option<Pos2> = None;
        for (vx, vy) in run {
            let p = Pos2::new(
                val_to_px(vx, x0, x1, inner.left(), inner.right()),
                val_to_px(vy, y0, y1, inner.bottom(), inner.top()),
            );
            if style == LineStyle::Step {
                if let Some(pr) = prev {
                    pts.push(Pos2::new(p.x, pr.y));
                }
            }
            pts.push(p);
            prev = Some(p);
        }
        if pts.len() >= 2 {
            painter.add(egui::Shape::line(pts.clone(), stroke));
        }
        if draw_dots || pts.len() == 1 {
            for p in pts {
                painter.circle_filled(p, (width + 0.8).max(2.0), color);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_grid_and_axes(
    painter: &egui::Painter,
    inner: Rect,
    x0: f64,
    x1: f64,
    yl: (f64, f64),
    yr: Option<(f64, f64)>,
    show_grid: bool,
    p: &Palette,
) {
    let span_x = (x1 - x0).max(1e-12);
    let max_x_ticks = ((inner.width() / 110.0).floor() as usize).clamp(2, 8);
    for t in nice_ticks(x0, x1, max_x_ticks) {
        let px = val_to_px(t, x0, x1, inner.left(), inner.right());
        if show_grid {
            painter.line_segment(
                [Pos2::new(px, inner.top()), Pos2::new(px, inner.bottom())],
                Stroke::new(1.0_f32, p.line),
            );
        }
        painter.text(
            Pos2::new(px, inner.bottom() + 4.0),
            Align2::CENTER_TOP,
            fmt_x(t, span_x),
            FontId::monospace(10.5),
            p.ink_muted,
        );
    }
    for t in nice_ticks(yl.0, yl.1, 6) {
        let py = val_to_px(t, yl.0, yl.1, inner.bottom(), inner.top());
        if show_grid {
            painter.line_segment(
                [Pos2::new(inner.left(), py), Pos2::new(inner.right(), py)],
                Stroke::new(1.0_f32, p.line),
            );
        }
        painter.text(
            Pos2::new(inner.left() - 6.0, py),
            Align2::RIGHT_CENTER,
            fmt_num(t, 4),
            FontId::monospace(10.5),
            p.ink_muted,
        );
    }
    if let Some((r0, r1)) = yr {
        for t in nice_ticks(r0, r1, 6) {
            let py = val_to_px(t, r0, r1, inner.bottom(), inner.top());
            painter.text(
                Pos2::new(inner.right() + 6.0, py),
                Align2::LEFT_CENTER,
                fmt_num(t, 4),
                FontId::monospace(10.5),
                p.ink_muted,
            );
        }
    }
    painter.rect_stroke(
        inner,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, p.line_strong),
        StrokeKind::Inside,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_split_grid(
    painter: &egui::Painter,
    inner: Rect,
    x0: f64,
    x1: f64,
    y0: f64,
    y1: f64,
    draw_x_labels: bool,
    show_grid: bool,
    p: &Palette,
) {
    let span_x = (x1 - x0).max(1e-12);
    let max_x_ticks = ((inner.width() / 110.0).floor() as usize).clamp(2, 8);
    for t in nice_ticks(x0, x1, max_x_ticks) {
        let px = val_to_px(t, x0, x1, inner.left(), inner.right());
        if show_grid {
            painter.line_segment(
                [Pos2::new(px, inner.top()), Pos2::new(px, inner.bottom())],
                Stroke::new(1.0_f32, p.line),
            );
        }
        if draw_x_labels {
            painter.text(
                Pos2::new(px, inner.bottom() + 4.0),
                Align2::CENTER_TOP,
                fmt_x(t, span_x),
                FontId::monospace(10.5),
                p.ink_muted,
            );
        }
    }
    let y_ticks = nice_ticks(y0, y1, 4);
    for t in y_ticks {
        let py = val_to_px(t, y0, y1, inner.bottom(), inner.top());
        if show_grid {
            painter.line_segment(
                [Pos2::new(inner.left(), py), Pos2::new(inner.right(), py)],
                Stroke::new(1.0_f32, p.line),
            );
        }
        painter.text(
            Pos2::new(inner.left() - 6.0, py),
            Align2::RIGHT_CENTER,
            fmt_num(t, 4),
            FontId::monospace(10.0),
            p.ink_muted,
        );
    }
    painter.rect_stroke(
        inner,
        CornerRadius::ZERO,
        Stroke::new(1.0_f32, p.line_strong),
        StrokeKind::Inside,
    );
}

fn pad_y_bounds(lo: f64, hi: f64) -> (f64, f64) {
    if !lo.is_finite() || !hi.is_finite() {
        (-1.0, 1.0)
    } else if (hi - lo).abs() < 1e-12 {
        let pad = (lo.abs() * 0.1).max(1.0);
        (lo - pad, hi + pad)
    } else {
        let pad = (hi - lo) * 0.06;
        (lo - pad, hi + pad)
    }
}

fn val_to_px(v: f64, v0: f64, v1: f64, px0: f32, px1: f32) -> f32 {
    let span = v1 - v0;
    if !span.is_finite() || span.abs() < 1e-12 {
        return 0.5 * (px0 + px1);
    }
    let t = (v - v0) / span;
    px0 + t as f32 * (px1 - px0)
}

fn px_to_val(px: f32, px0: f32, px1: f32, v0: f64, v1: f64) -> f64 {
    let span = (px1 - px0) as f64;
    if !span.is_finite() || span.abs() < 1e-12 {
        return 0.5 * (v0 + v1);
    }
    let t = (px - px0) as f64 / span;
    v0 + t * (v1 - v0)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn fmt_bytes(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.2} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn csv_quote(s: &str) -> String {
    if s.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

/// 判断文件扩展名是否适合作为 CSV/文本波形数据加载。
pub fn is_csv_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| {
        matches!(
            e.to_ascii_lowercase().as_str(),
            "csv" | "tsv" | "txt" | "log"
        )
    })
}

/// 严格限制在可用宽度内的紧凑右对齐行：右侧先放按钮，左侧内容自动裁剪，绝不撑宽 SidePanel。
fn compact_rtl_row<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let w = ui.available_width().max(40.0);
    let size = Vec2::new(w, height);
    ui.allocate_ui_with_layout(
        size,
        egui::Layout::right_to_left(egui::Align::Center),
        |ui| {
            // 覆盖全局 32px 最小交互尺寸，避免紧凑行内的复选框与 L/R 按钮上下被裁切
            let sp = ui.spacing_mut();
            sp.interact_size = Vec2::new(18.0, (height - 4.0).max(16.0));
            sp.button_padding = Vec2::new(5.0, 1.0);
            sp.item_spacing.x = 6.0;
            let clip = ui.max_rect().intersect(ui.clip_rect());
            ui.set_clip_rect(clip);
            add(ui)
        },
    )
    .inner
}

/// 判断列名是否像时间戳/索引列，避免自动勾选后把真实信号量程压扁。
fn is_time_like_col(short_name: &str) -> bool {
    let low = short_name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "t" | "time"
            | "time_s"
            | "time.s"
            | "time_sec"
            | "time_ms"
            | "time_us"
            | "times"
            | "timems"
            | "timeus"
            | "timestamp"
            | "host_time"
            | "host.time"
            | "sample_tick"
            | "sample.tick"
            | "tick"
    ) || low.starts_with("elapsed")
}

/// 将 `Event::MouseWheel` 的原始增量换算成柔和且限幅的滚轮档位。
fn wheel_notches(unit: egui::MouseWheelUnit, raw_delta: f32) -> f64 {
    let n = match unit {
        egui::MouseWheelUnit::Line => raw_delta as f64 * 0.45,
        egui::MouseWheelUnit::Point => raw_delta as f64 / 75.0,
        egui::MouseWheelUnit::Page => raw_delta as f64 * 1.5,
    };
    n.clamp(-2.0, 2.0)
}

fn zoom_factor_from_notches(notches: f64) -> f64 {
    0.88_f64.powf(notches.clamp(-2.5, 2.5))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn envelope_decimation_preserves_spike_and_nan_breaks() {
        let n = 1000usize;
        let xs: Vec<f64> = (0..n).map(|i| i as f64).collect();
        let mut ys = vec![0.0; n];
        ys[250] = 100.0;
        ys[251] = -80.0;
        ys[500] = f64::NAN;
        let (runs, dots) = decimate_envelope(&xs, &ys, true, 0.0, 999.0, 100);
        assert!(!dots);
        assert_eq!(runs.len(), 2, "NaN should split polyline into two runs");
        let max_y = runs
            .iter()
            .flatten()
            .map(|p| p.1)
            .fold(f64::NEG_INFINITY, f64::max);
        let min_y = runs
            .iter()
            .flatten()
            .map(|p| p.1)
            .fold(f64::INFINITY, f64::min);
        assert_eq!(max_y, 100.0);
        assert_eq!(min_y, -80.0);
    }

    #[test]
    fn export_svg_and_window_csv_work() {
        let mut viewer = CsvViewer::new();
        viewer.load_sample();
        viewer.x_min = 0.5;
        viewer.x_max = 0.6;
        let svg = viewer.export_svg(800, 400, true);
        assert!(svg.starts_with("<svg "));
        assert!(svg.contains("<polyline "));
        assert!(svg.contains("</svg>"));

        let ds_id = viewer.datasets[0].id;
        let csv = viewer.export_window_csv(ds_id).unwrap();
        let lines: Vec<&str> = csv.lines().collect();
        assert!(lines[0].starts_with("time_s,"));
        // 0.5..=0.6 at 1ms step = 101 rows + 1 header
        assert_eq!(lines.len(), 102);
    }

    #[test]
    fn wheel_zoom_is_gentle_and_skips_time_columns() {
        assert!(is_time_like_col("host_time"));
        assert!(is_time_like_col("sample_tick"));
        assert!(!is_time_like_col("motor_fric_0.feedback_.velocity"));

        let n_line = wheel_notches(egui::MouseWheelUnit::Line, 1.0);
        let f_in = zoom_factor_from_notches(n_line);
        assert!(f_in > 0.90 && f_in < 0.99, "f_in={f_in}");
        let n_big = wheel_notches(egui::MouseWheelUnit::Point, -500.0);
        let f_out = zoom_factor_from_notches(n_big);
        assert!(f_out > 1.0 && f_out < 1.4, "f_out={f_out}");
    }

    #[test]
    fn live_series_derive_and_welford_stats_work() {
        use crate::gui::model::MathOp;
        use crate::gui::series::Series;
        let mut a = Series::new(10.0, 1000);
        let mut b = Series::new(10.0, 1000);
        for i in 0..100 {
            let t = i as f64 * 0.01;
            a.push(t, 1_798_052_151.0 + i as f64);
            b.push(t, 1_798_052_151.0);
        }
        let d = Series::derive(&a, &b, MathOp::Sub, 10.0, 1000);
        let st = d.stats_in_range(0.0, 1.0).unwrap();
        assert_eq!(st.count, 100);
        assert!((st.min - 0.0).abs() < 1e-6);
        assert!((st.max - 99.0).abs() < 1e-6);
        assert!((st.mean - 49.5).abs() < 1e-6);

        let st_a = a.stats_in_range(0.0, 1.0).unwrap();
        assert!(st_a.rms >= st_a.mean, "rms={} mean={}", st_a.rms, st_a.mean);
    }

    #[test]
    fn envelope_deduplicates_and_svg_honors_scatter_and_grid() {
        let xs: Vec<f64> = (0..500).map(|i| i as f64).collect();
        let ys = vec![5.0; 500];
        let (runs, _) = decimate_envelope(&xs, &ys, true, 0.0, 499.0, 10);
        assert_eq!(runs.len(), 1);
        for w in runs[0].windows(2) {
            assert!(
                w[0].0 < w[1].0,
                "duplicate or backward x: {:?} {:?}",
                w[0],
                w[1]
            );
        }

        let mut viewer = CsvViewer::new();
        viewer.load_sample();
        viewer.show_grid = false;
        viewer.line_style = LineStyle::Scatter;
        viewer.x_min = 0.0;
        viewer.x_max = 0.05;
        let svg = viewer.export_svg(640, 320, false);
        assert!(svg.contains("<circle "));
        assert!(!svg.contains("stroke=\"#d3d6d3\""));
    }
}
