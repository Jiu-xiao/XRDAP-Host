//! CSV 工程分析：安全公式表达式求值、滑动平均、Hann 窗 Cooley-Tukey FFT、窗口统计与格式化。

use std::f64::consts::{E, PI};

use super::parser::Dataset;
use xrdap::lang::tr;

/// 数据分析区间范围：当前绘图窗口，或 A–B 游标区间。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnalysisScope {
    Window,
    Cursors,
}

/// 阶跃响应分析指标（供离线 CSV 与实时调试共用）。
#[derive(Debug, Clone, Copy)]
pub struct StepResponse {
    pub count: usize,
    pub t_start: f64,
    pub t_end: f64,
    pub y0: f64,
    pub y_ss: f64,
    pub step: f64,
    pub rise_time: Option<f64>,
    pub peak_val: f64,
    pub peak_t: f64,
    pub overshoot_pct: f64,
    pub settle_pct: f64,
    pub settle_time: Option<f64>,
    pub target: Option<f64>,
    pub steady_err: Option<f64>,
}

impl StepResponse {
    pub fn peak_time_rel(&self) -> f64 {
        (self.peak_t - self.t_start).max(0.0)
    }
}

/// 在 `(xs, ys)` 区间内计算阶跃响应指标。支持正向与负向阶跃；
/// `settle_pct` 为调节误差带比例（如 `0.02` 表示 `±2%`）。
pub fn compute_step_response(
    xs: &[f64],
    ys: &[f64],
    target_opt: Option<f64>,
    settle_pct: f64,
) -> Result<StepResponse, String> {
    let pairs: Vec<(f64, f64)> = xs
        .iter()
        .zip(ys.iter())
        .filter(|(&x, &y)| x.is_finite() && y.is_finite())
        .map(|(&x, &y)| (x, y))
        .collect();
    if pairs.len() < 10 {
        return Err(tr(
            "Need at least 10 valid points in range for step response",
            "当前区间有效点少于 10 个，无法计算阶跃响应",
        )
        .into());
    }
    let t_start = pairs[0].0;
    let t_end = pairs[pairs.len() - 1].0;
    if t_end <= t_start || !t_start.is_finite() || !t_end.is_finite() {
        return Err(tr(
            "Time span must be positive to compute step response",
            "当前区间 X 轴跨度必须大于 0",
        )
        .into());
    }

    let n0 = (pairs.len() / 20).clamp(1, 10);
    let y0 = pairs[..n0].iter().map(|p| p.1).sum::<f64>() / n0 as f64;
    let nss = (pairs.len() / 10).clamp(2, 20).min(pairs.len());
    let y_ss = pairs[pairs.len() - nss..].iter().map(|p| p.1).sum::<f64>() / nss as f64;
    let step = y_ss - y0;
    if !step.is_finite() || step.abs() < 1e-12 {
        return Err(tr(
            "Signal step amplitude is too small (y_ss ≈ y0)",
            "信号阶跃幅值过小（终值 ≈ 初值），请调整窗口或 A–B 游标",
        )
        .into());
    }

    let progress = |y: f64| (y - y0) / step;
    let interp_crossing = |level: f64, from: usize| -> Option<(usize, f64)> {
        if progress(pairs[from].1) >= level {
            return Some((from, pairs[from].0));
        }
        for i in (from + 1)..pairs.len() {
            let p0 = progress(pairs[i - 1].1);
            let p1 = progress(pairs[i].1);
            if p0 < level && p1 >= level {
                let denom = p1 - p0;
                let alpha = if denom.abs() > 1e-15 {
                    ((level - p0) / denom).clamp(0.0, 1.0)
                } else {
                    0.0
                };
                return Some((i, pairs[i - 1].0 + alpha * (pairs[i].0 - pairs[i - 1].0)));
            }
        }
        None
    };

    let cross_10 = interp_crossing(0.1, 0);
    let cross_90 = cross_10.and_then(|(idx, _)| interp_crossing(0.9, idx));
    let t_10 = cross_10.map(|(_, t)| t);
    let t_90 = cross_90.map(|(_, t)| t);
    let rise_time = match (t_10, t_90) {
        (Some(a), Some(b)) if b >= a => Some(b - a),
        _ => None,
    };

    let mut peak_val = pairs[0].1;
    let mut peak_t = pairs[0].0;
    let mut best_p = progress(peak_val);
    for &(t, y) in &pairs[1..] {
        let p = progress(y);
        if p > best_p {
            best_p = p;
            peak_val = y;
            peak_t = t;
        }
    }
    let overshoot_pct = ((best_p - 1.0) * 100.0).max(0.0);

    let pct = settle_pct.clamp(1e-4, 0.5);
    let band = pct * step.abs();
    let last_out = pairs.iter().rposition(|&(_, y)| (y - y_ss).abs() > band);
    let settle_time = match last_out {
        None => Some(0.0),
        Some(idx) if idx + 1 >= pairs.len() => None,
        Some(idx) => Some((pairs[idx + 1].0 - t_start).max(0.0)),
    };

    let target = target_opt.filter(|v| v.is_finite());
    let steady_err = target.map(|tgt| tgt - y_ss);

    Ok(StepResponse {
        count: pairs.len(),
        t_start,
        t_end,
        y0,
        y_ss,
        step,
        rise_time,
        peak_val,
        peak_t,
        overshoot_pct,
        settle_pct: pct,
        settle_time,
        target,
        steady_err,
    })
}

/// 计算窗口统计信息。
#[derive(Debug, Clone, Copy)]
pub struct WindowStats {
    pub count: usize,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub std: f64,
    pub rms: f64,
    pub first: f64,
    pub last: f64,
}

impl WindowStats {
    pub fn pk_pk(&self) -> f64 {
        self.max - self.min
    }
    pub fn delta(&self) -> f64 {
        self.last - self.first
    }
}

/// Welford 在线算法累计统计，避免超大直流偏置（如 Unix 时间戳）相减丢精度。
pub fn welford_stats(iter: impl Iterator<Item = f64>) -> Option<WindowStats> {
    let mut count = 0usize;
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut mean = 0.0;
    let mut m2 = 0.0;
    let mut first = f64::NAN;
    let mut last = f64::NAN;
    for v in iter {
        if !v.is_finite() {
            continue;
        }
        if count == 0 {
            first = v;
        }
        last = v;
        min = min.min(v);
        max = max.max(v);
        count += 1;
        let delta = v - mean;
        mean += delta / count as f64;
        let delta2 = v - mean;
        m2 += delta * delta2;
    }
    if count == 0 {
        return None;
    }
    let var = (m2 / count as f64).max(0.0);
    let rms = (mean * mean + var).sqrt();
    Some(WindowStats {
        count,
        min,
        max,
        mean,
        std: var.sqrt(),
        rms,
        first,
        last,
    })
}

pub fn compute_stats(ds: &Dataset, values: &[f64], x0: f64, x1: f64) -> Option<WindowStats> {
    let (i0, i1) = ds.range_indices(x0, x1);
    if ds.rows == 0 {
        return None;
    }
    let mono = ds.is_monotonic_x;
    welford_stats((i0..=i1).filter_map(|i| {
        let x = ds.x_arr[i];
        if mono && (x < x0 || x > x1) {
            None
        } else {
            Some(values[i])
        }
    }))
}

/// NaN 安全且定期重算防浮点漂移的滑动窗口中心均值（SMA）。
pub fn compute_sma(arr: &[f64], w: usize) -> Vec<f64> {
    let n = arr.len();
    if w <= 1 || n == 0 {
        return arr.to_vec();
    }
    let mut out = vec![f64::NAN; n];
    let half = w / 2;
    let resync_every = w.max(64);
    let mut sum = 0.0;
    let mut cnt = 0usize;
    let mut l = 0usize;
    let mut r_plus_1 = 0usize;
    let mut max_abs_in_sum = 0.0_f64;
    for (i, slot) in out.iter_mut().enumerate() {
        let target_l = i.saturating_sub(half);
        let target_r_excl = (i + half + 1).min(n);
        let mut need_resync = i > 0 && i.is_multiple_of(resync_every);
        while r_plus_1 < target_r_excl {
            let v = arr[r_plus_1];
            if v.is_finite() {
                sum += v;
                cnt += 1;
                max_abs_in_sum = max_abs_in_sum.max(v.abs());
            }
            r_plus_1 += 1;
        }
        while l < target_l {
            let v = arr[l];
            if v.is_finite() {
                if v.abs() >= max_abs_in_sum * 0.5 && max_abs_in_sum > 0.0 {
                    need_resync = true;
                }
                sum -= v;
                cnt -= 1;
            }
            l += 1;
        }
        if need_resync {
            sum = 0.0;
            cnt = 0;
            max_abs_in_sum = 0.0;
            for &v in &arr[target_l..target_r_excl] {
                if v.is_finite() {
                    sum += v;
                    cnt += 1;
                    max_abs_in_sum = max_abs_in_sum.max(v.abs());
                }
            }
        }
        if cnt > 0 {
            *slot = sum / cnt as f64;
        }
    }
    out
}

/// 基-2 Cooley-Tukey FFT（原地计算）。`re.len()` 必须为 2 的幂。
pub fn fft_radix2(re: &mut [f64], im: &mut [f64]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two());
    let mut j = 0usize;
    for i in 0..n {
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
        let mut m = n >> 1;
        while m >= 1 && j >= m {
            j -= m;
            m >>= 1;
        }
        j += m;
    }
    let mut size = 2usize;
    while size <= n {
        let half = size >> 1;
        let angle = (-2.0 * PI) / size as f64;
        let (w_mul_r, w_mul_i) = (angle.cos(), angle.sin());
        let mut start = 0usize;
        while start < n {
            let (mut wr, mut wi) = (1.0, 0.0);
            for k in 0..half {
                let i0 = start + k;
                let i1 = i0 + half;
                let tr = wr * re[i1] - wi * im[i1];
                let ti = wr * im[i1] + wi * re[i1];
                re[i1] = re[i0] - tr;
                im[i1] = im[i0] - ti;
                re[i0] += tr;
                im[i0] += ti;
                let nwr = wr * w_mul_r - wi * w_mul_i;
                wi = wr * w_mul_i + wi * w_mul_r;
                wr = nwr;
            }
            start += size;
        }
        size <<= 1;
    }
}

/// Hann 窗加权 FFT 结果。
#[derive(Debug, Clone)]
pub struct FftResult {
    pub n: usize,
    pub fs_est: f64,
    pub freq_res: f64,
    pub f_max: f64,
    pub peak_freq: f64,
    pub peak_amp: f64,
    pub freqs: Vec<f64>,
    /// 线性幅值（`k = 1..n/2`），需要 dB 时再做 `20 * log10(amp.max(1e-12))`。
    pub amps: Vec<f64>,
}

pub fn compute_window_fft(
    ds: &Dataset,
    values: &[f64],
    x0: f64,
    x1: f64,
) -> Result<FftResult, String> {
    let (i0, i1) = ds.range_indices(x0, x1);
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for i in i0..=i1 {
        let x = ds.x_arr[i];
        if ds.is_monotonic_x && (x < x0 || x > x1) {
            continue;
        }
        let y = values[i];
        if x.is_finite() && y.is_finite() {
            xs.push(x);
            ys.push(y);
        }
    }
    compute_fft_xy(&xs, &ys)
}

/// 直接在 `(xs, ys)` 序列上计算 Hann 窗加权 FFT（供离线 CSV 与实时调试共用）。
pub fn compute_fft_xy(xs: &[f64], ys: &[f64]) -> Result<FftResult, String> {
    let n = xs.len().min(ys.len());
    if n < 16 {
        return Err("当前窗口有效点少于 16，请增大窗口或继续采样".into());
    }
    let xs = &xs[..n];
    let ys = &ys[..n];
    let step_d = ((n - 1) / 500).max(1);
    let mut dxs = Vec::new();
    let mut i = step_d;
    while i < n {
        let d = (xs[i] - xs[i - step_d]) / step_d as f64;
        if d > 0.0 {
            dxs.push(d);
        }
        i += step_d;
    }
    dxs.sort_by(f64::total_cmp);
    let med_dt = dxs.get(dxs.len() / 2).copied().unwrap_or(1.0);
    let fs_est = 1.0 / med_dt;

    let mut m = 1usize;
    let limit = xs.len().min(32_768);
    while m * 2 <= limit {
        m <<= 1;
    }
    let mut re = vec![0.0; m];
    let mut im = vec![0.0; m];
    let x_start = xs[0];
    let x_end = xs[xs.len() - 1];
    let span = x_end - x_start;
    if span <= 0.0 || !span.is_finite() {
        return Err("当前窗口 X 轴跨度为 0，无法计算 FFT".into());
    }
    let dt_u = span / (m - 1).max(1) as f64;
    let mut p = 0usize;
    let mut mean = 0.0;
    for (idx, slot) in re.iter_mut().enumerate() {
        let t = x_start + idx as f64 * dt_u;
        while p + 1 < xs.len() && xs[p + 1] < t {
            p += 1;
        }
        let p1 = (p + 1).min(xs.len() - 1);
        let t0 = xs[p];
        let t1 = xs[p1];
        let alpha = if t1 > t0 { (t - t0) / (t1 - t0) } else { 0.0 };
        let v = ys[p] + alpha * (ys[p1] - ys[p]);
        *slot = v;
        mean += v;
    }
    mean /= m as f64;
    let mut w_sum = 0.0;
    for (idx, slot) in re.iter_mut().enumerate() {
        let win = 0.5 * (1.0 - ((2.0 * PI * idx as f64) / (m - 1).max(1) as f64).cos());
        *slot = (*slot - mean) * win;
        w_sum += win;
    }
    fft_radix2(&mut re, &mut im);

    let fs_uniform = 1.0 / dt_u;
    let freq_res = fs_uniform / m as f64;
    let half = m >> 1;
    let mut freqs = Vec::with_capacity(half.saturating_sub(1));
    let mut amps = Vec::with_capacity(half.saturating_sub(1));
    let mut peak_bin = 1usize;
    let mut peak_amp = 0.0;
    for k in 1..half {
        let amp = (2.0 * re[k].hypot(im[k])) / w_sum.max(1e-12);
        freqs.push(k as f64 * freq_res);
        amps.push(amp);
        if amp > peak_amp {
            peak_amp = amp;
            peak_bin = k;
        }
    }
    Ok(FftResult {
        n: m,
        fs_est,
        freq_res,
        f_max: fs_uniform / 2.0,
        peak_freq: peak_bin as f64 * freq_res,
        peak_amp,
        freqs,
        amps,
    })
}

// ==================== 数值/坐标格式化 ====================

pub fn fmt_num(v: f64, sig: usize) -> String {
    if !v.is_finite() {
        return "NaN".into();
    }
    let a = v.abs();
    if a == 0.0 {
        return "0".into();
    }
    if !(1e-3..1e6).contains(&a) {
        return format!("{v:.sig$e}");
    }
    let formatted = format!("{v:.prec$}", prec = sig.min(6));
    formatted
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_string()
}

pub fn fmt_x(v: f64, span: f64) -> String {
    if !v.is_finite() {
        return "NaN".into();
    }
    let s = span.abs().max(1e-12);
    if v.abs() >= 1e7 && s < 1e4 {
        format!("{v:.3e}")
    } else if s < 0.01 {
        format!("{v:.5}")
    } else if s < 0.2 {
        format!("{v:.4}")
    } else if s < 3.0 {
        format!("{v:.3}")
    } else if s < 40.0 {
        format!("{v:.2}")
    } else if s < 1000.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

pub fn nice_ticks(min_val: f64, max_val: f64, max_ticks: usize) -> Vec<f64> {
    let span = max_val - min_val;
    if span <= 0.0 || !span.is_finite() {
        return vec![min_val];
    }
    let rough = span / max_ticks.max(2) as f64;
    let mag = 10f64.powf(rough.log10().floor());
    let norm = rough / mag;
    let step = if norm <= 1.0 {
        mag
    } else if norm <= 2.0 {
        2.0 * mag
    } else if norm <= 2.5 {
        2.5 * mag
    } else if norm <= 5.0 {
        5.0 * mag
    } else {
        10.0 * mag
    };
    if step <= 0.0 || !step.is_finite() {
        return vec![min_val];
    }
    let start = (min_val / step).ceil() * step;
    if !start.is_finite() {
        return vec![min_val];
    }
    let mut out = Vec::new();
    let mut v = start;
    while v <= max_val + step * 1e-9 && out.len() < 60 {
        out.push(if v.abs() < step * 1e-9 { 0.0 } else { v });
        let next = v + step;
        if next <= v {
            break;
        }
        v = next;
    }
    out
}

// ==================== 安全公式表达式求值器 ====================

#[derive(Debug, Clone)]
enum Tok {
    Num(f64),
    Id(String),
    Op(char),
}

#[derive(Clone)]
enum Val {
    Scalar(f64),
    Arr(Vec<f64>),
}

impl Val {
    fn into_arr(self, len: usize) -> Vec<f64> {
        match self {
            Val::Arr(v) => v,
            Val::Scalar(s) => vec![s; len],
        }
    }

    fn bin(self, rhs: Val, len: usize, f: impl Fn(f64, f64) -> f64) -> Val {
        match (self, rhs) {
            (Val::Scalar(a), Val::Scalar(b)) => Val::Scalar(f(a, b)),
            (Val::Arr(a), Val::Arr(b)) => Val::Arr((0..len).map(|i| f(a[i], b[i])).collect()),
            (Val::Arr(a), Val::Scalar(b)) => Val::Arr(a.into_iter().map(|x| f(x, b)).collect()),
            (Val::Scalar(a), Val::Arr(b)) => Val::Arr(b.into_iter().map(|y| f(a, y)).collect()),
        }
    }

    fn map(self, f: impl Fn(f64) -> f64) -> Val {
        match self {
            Val::Scalar(a) => Val::Scalar(f(a)),
            Val::Arr(a) => Val::Arr(a.into_iter().map(f).collect()),
        }
    }
}

fn tokenize(expr: &str) -> Result<Vec<Tok>, String> {
    let chars: Vec<char> = expr.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if "+-*/^(),".contains(ch) {
            out.push(Tok::Op(ch));
            i += 1;
            continue;
        }
        if ch.is_ascii_digit() || ch == '.' {
            let s = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            if i < chars.len() && matches!(chars[i], 'e' | 'E') {
                i += 1;
                if i < chars.len() && matches!(chars[i], '+' | '-') {
                    i += 1;
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let text: String = chars[s..i].iter().collect();
            let v: f64 = text.parse().map_err(|_| format!("无效数字: {text}"))?;
            if !v.is_finite() {
                return Err(format!("无效数字: {text}"));
            }
            out.push(Tok::Num(v));
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let s = i;
            while i < chars.len() {
                let c = chars[i];
                let dot_ident = c == '.'
                    && chars
                        .get(i + 1)
                        .is_some_and(|n| n.is_ascii_alphabetic() || *n == '_');
                if c.is_ascii_alphanumeric() || c == '_' || dot_ident {
                    i += 1;
                } else {
                    break;
                }
            }
            let text: String = chars[s..i].iter().collect();
            out.push(Tok::Id(text));
            continue;
        }
        return Err(format!("无法识别的字符: '{ch}'"));
    }
    if out.is_empty() {
        return Err("请输入表达式".into());
    }
    Ok(out)
}

struct FormulaParser<'a> {
    toks: Vec<Tok>,
    pos: usize,
    ds: &'a Dataset,
}

impl FormulaParser<'_> {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn eat(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    fn eat_op(&mut self, expected: char) -> Result<(), String> {
        match self.eat() {
            Some(Tok::Op(c)) if c == expected => Ok(()),
            _ => Err(format!("语法错误，期望 '{expected}'")),
        }
    }

    fn parse_expr(&mut self) -> Result<Val, String> {
        let len = self.ds.rows;
        let mut left = self.parse_term()?;
        while let Some(&Tok::Op(op @ ('+' | '-'))) = self.peek() {
            self.eat();
            let right = self.parse_term()?;
            left = if op == '+' {
                left.bin(right, len, |a, b| a + b)
            } else {
                left.bin(right, len, |a, b| a - b)
            };
        }
        Ok(left)
    }

    fn parse_term(&mut self) -> Result<Val, String> {
        let len = self.ds.rows;
        let mut left = self.parse_pow()?;
        while let Some(&Tok::Op(op @ ('*' | '/'))) = self.peek() {
            self.eat();
            let right = self.parse_pow()?;
            left = if op == '*' {
                left.bin(right, len, |a, b| a * b)
            } else {
                left.bin(right, len, |a, b| a / b)
            };
        }
        Ok(left)
    }

    fn parse_pow(&mut self) -> Result<Val, String> {
        let len = self.ds.rows;
        let mut base = self.parse_unary()?;
        if let Some(&Tok::Op('^')) = self.peek() {
            self.eat();
            let exp = self.parse_pow()?;
            base = base.bin(exp, len, f64::powf);
        }
        Ok(base)
    }

    fn parse_unary(&mut self) -> Result<Val, String> {
        match self.peek() {
            Some(Tok::Op('+')) => {
                self.eat();
                self.parse_unary()
            }
            Some(Tok::Op('-')) => {
                self.eat();
                Ok(self.parse_unary()?.map(|v| -v))
            }
            _ => self.parse_primary(),
        }
    }

    fn parse_primary(&mut self) -> Result<Val, String> {
        let len = self.ds.rows;
        match self.eat() {
            Some(Tok::Num(v)) => Ok(Val::Scalar(v)),
            Some(Tok::Op('(')) => {
                let v = self.parse_expr()?;
                self.eat_op(')')?;
                Ok(v)
            }
            Some(Tok::Id(id)) => {
                if matches!(self.peek(), Some(Tok::Op('('))) {
                    self.eat();
                    let mut args = Vec::new();
                    if !matches!(self.peek(), Some(Tok::Op(')'))) {
                        args.push(self.parse_expr()?);
                        while matches!(self.peek(), Some(Tok::Op(','))) {
                            self.eat();
                            args.push(self.parse_expr()?);
                        }
                    }
                    self.eat_op(')')?;
                    return self.call_func(&id, args);
                }
                let low = id.to_ascii_lowercase();
                if low == "pi" {
                    return Ok(Val::Scalar(PI));
                }
                if low == "e" {
                    return Ok(Val::Scalar(E));
                }
                if id == "x" || id == "X" {
                    return Ok(Val::Arr(self.ds.x_arr.clone()));
                }
                if id == "i" || id == "I" {
                    return Ok(Val::Arr((0..len).map(|k| k as f64).collect()));
                }
                if let Some(rest) = low.strip_prefix('c') {
                    if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                        let ci: usize = rest.parse().map_err(|_| format!("列索引无效: {id}"))?;
                        let col = self.ds.columns.get(ci).ok_or_else(|| {
                            format!(
                                "列索引越界: {id}（有效范围 c0–c{}）",
                                self.ds.columns.len().saturating_sub(1)
                            )
                        })?;
                        return Ok(Val::Arr(col.values.clone()));
                    }
                }
                if let Some(col) = self
                    .ds
                    .columns
                    .iter()
                    .find(|c| c.short_name == id || c.name == id)
                {
                    return Ok(Val::Arr(col.values.clone()));
                }
                Err(format!("未知变量: {id}（可用 c0, c1, ... 引用列）"))
            }
            _ => Err("表达式不完整".into()),
        }
    }

    fn call_func(&self, name: &str, mut args: Vec<Val>) -> Result<Val, String> {
        let len = self.ds.rows;
        let f = name.to_ascii_lowercase();
        let need = |n: usize, len_a: usize| {
            if len_a < n {
                Err(format!("函数 {name} 至少需要 {n} 个参数"))
            } else {
                Ok(())
            }
        };
        match f.as_str() {
            "abs" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::abs))
            }
            "sqrt" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::sqrt))
            }
            "sin" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::sin))
            }
            "cos" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::cos))
            }
            "tan" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::tan))
            }
            "asin" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::asin))
            }
            "acos" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::acos))
            }
            "atan" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::atan))
            }
            "log" | "ln" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::ln))
            }
            "log10" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::log10))
            }
            "exp" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::exp))
            }
            "floor" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::floor))
            }
            "ceil" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::ceil))
            }
            "round" => {
                need(1, args.len())?;
                Ok(args.remove(0).map(f64::round))
            }
            "min" => {
                need(2, args.len())?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(a.bin(b, len, f64::min))
            }
            "max" => {
                need(2, args.len())?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(a.bin(b, len, f64::max))
            }
            "pow" => {
                need(2, args.len())?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(a.bin(b, len, f64::powf))
            }
            "hypot" => {
                need(2, args.len())?;
                let b = args.remove(1);
                let a = args.remove(0);
                Ok(a.bin(b, len, f64::hypot))
            }
            "clamp" => {
                need(3, args.len())?;
                let hi = match args.remove(2) {
                    Val::Scalar(v) => v,
                    Val::Arr(v) => v.first().copied().unwrap_or(1.0),
                };
                let lo = match args.remove(1) {
                    Val::Scalar(v) => v,
                    Val::Arr(v) => v.first().copied().unwrap_or(0.0),
                };
                if !lo.is_finite() || !hi.is_finite() || lo > hi {
                    return Err("clamp 参数无效：要求 lo、hi 为有限数且 lo <= hi".into());
                }
                let a = args.remove(0).into_arr(len);
                Ok(Val::Arr(a.into_iter().map(|v| v.clamp(lo, hi)).collect()))
            }
            "diff" => {
                need(1, args.len())?;
                let a = args.remove(0).into_arr(len);
                let mut out = vec![f64::NAN; len];
                for k in 1..len {
                    out[k] = a[k] - a[k - 1];
                }
                Ok(Val::Arr(out))
            }
            "deriv" => {
                need(1, args.len())?;
                let a = args.remove(0).into_arr(len);
                let mut out = vec![f64::NAN; len];
                for k in 1..len {
                    let dx = self.ds.x_arr[k] - self.ds.x_arr[k - 1];
                    if dx != 0.0 {
                        out[k] = (a[k] - a[k - 1]) / dx;
                    }
                }
                Ok(Val::Arr(out))
            }
            "sma" => {
                need(1, args.len())?;
                let w_raw = args
                    .get(1)
                    .map(|v| match v {
                        Val::Scalar(s) => *s,
                        Val::Arr(a) => a.first().copied().unwrap_or(5.0),
                    })
                    .unwrap_or(5.0);
                if !w_raw.is_finite() || w_raw < 1.0 {
                    return Err("sma 窗口参数无效：要求 >= 1".into());
                }
                let w = w_raw.round().min(10_000.0) as usize;
                let a = args.remove(0).into_arr(len);
                Ok(Val::Arr(compute_sma(&a, w)))
            }
            "ema" => {
                need(1, args.len())?;
                let alpha_raw = args
                    .get(1)
                    .map(|v| match v {
                        Val::Scalar(s) => *s,
                        Val::Arr(a) => a.first().copied().unwrap_or(0.1),
                    })
                    .unwrap_or(0.1);
                if !alpha_raw.is_finite() {
                    return Err("ema 平滑系数无效".into());
                }
                let alpha = alpha_raw.clamp(1e-4, 1.0);
                let a = args.remove(0).into_arr(len);
                let mut out = vec![f64::NAN; len];
                let mut prev = f64::NAN;
                for (k, &v) in a.iter().enumerate() {
                    if !v.is_finite() {
                        out[k] = prev;
                        continue;
                    }
                    prev = if prev.is_finite() {
                        prev + alpha * (v - prev)
                    } else {
                        v
                    };
                    out[k] = prev;
                }
                Ok(Val::Arr(out))
            }
            "cum" => {
                need(1, args.len())?;
                let a = args.remove(0).into_arr(len);
                let mut out = Vec::with_capacity(len);
                let mut s = 0.0;
                for v in a {
                    if v.is_finite() {
                        s += v;
                    }
                    out.push(s);
                }
                Ok(Val::Arr(out))
            }
            "int" => {
                need(1, args.len())?;
                let a = args.remove(0).into_arr(len);
                let mut out = vec![0.0; len];
                let mut s = 0.0;
                for k in 1..len {
                    let dx = self.ds.x_arr[k] - self.ds.x_arr[k - 1];
                    if a[k].is_finite() && a[k - 1].is_finite() && dx.is_finite() {
                        s += 0.5 * (a[k] + a[k - 1]) * dx;
                    }
                    out[k] = s;
                }
                Ok(Val::Arr(out))
            }
            "detrend" => {
                need(1, args.len())?;
                let a = args.remove(0).into_arr(len);
                let (mut sum, mut cnt) = (0.0, 0usize);
                for &v in &a {
                    if v.is_finite() {
                        sum += v;
                        cnt += 1;
                    }
                }
                let mean = if cnt > 0 { sum / cnt as f64 } else { 0.0 };
                Ok(Val::Arr(a.into_iter().map(|v| v - mean).collect()))
            }
            _ => Err(format!("未知函数: {name}")),
        }
    }
}

/// 在 `ds` 上安全求值公式表达式，返回与 `ds.rows` 等长的 `Vec<f64>`。
pub fn eval_formula(expr: &str, ds: &Dataset) -> Result<Vec<f64>, String> {
    let toks = tokenize(expr)?;
    let mut p = FormulaParser { toks, pos: 0, ds };
    let val = p.parse_expr()?;
    if p.pos != p.toks.len() {
        return Err("表达式结尾存在多余内容".into());
    }
    Ok(val.into_arr(ds.rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::csv_viewer::parser::parse_csv;

    #[test]
    fn formula_eval_and_functions() {
        let text = "t,a,b\n0.0,1,4\n0.1,3,2\n0.2,5,0\n0.3,7,-2\n";
        let ds = parse_csv(1, text, "t.csv".into(), text.len()).unwrap();
        let diff = eval_formula("c1 - c2", &ds).unwrap();
        assert_eq!(diff, vec![-3.0, 1.0, 5.0, 9.0]);
        let deriv = eval_formula("deriv(c1)", &ds).unwrap();
        assert!(deriv[0].is_nan());
        assert!((deriv[1] - 20.0).abs() < 1e-9);
        let abs_v = eval_formula("abs(b)", &ds).unwrap();
        assert_eq!(abs_v, vec![4.0, 2.0, 0.0, 2.0]);
        let integ = eval_formula("int(c1)", &ds).unwrap();
        assert!((integ[1] - 0.2).abs() < 1e-9);
        assert!(eval_formula("clamp(c1, 5, 1)", &ds).is_err());
        assert!(eval_formula("unknown_fn(c1)", &ds).is_err());
    }

    #[test]
    fn fft_detects_dominant_frequency() {
        let n = 1000usize;
        let fs = 1000.0;
        let mut t = String::from("t,sig\n");
        for i in 0..n {
            let x = i as f64 / fs;
            let y = 2.0 * (2.0 * PI * 50.0 * x).sin() + 0.5 * (2.0 * PI * 180.0 * x).sin();
            t.push_str(&format!("{x:.6},{y:.6}\n"));
        }
        let ds = parse_csv(1, &t, "s.csv".into(), t.len()).unwrap();
        let res = compute_window_fft(&ds, &ds.columns[1].values, 0.0, 1.0).unwrap();
        assert!((res.peak_freq - 50.0).abs() < 3.0, "peak={}", res.peak_freq);
        assert!((res.fs_est - 1000.0).abs() < 1.0, "fs={}", res.fs_est);
    }

    #[test]
    fn sma_handles_nan() {
        let arr = vec![1.0, f64::NAN, 3.0, 5.0];
        let out = compute_sma(&arr, 3);
        assert!((out[0] - 1.0).abs() < 1e-9);
        assert!((out[1] - 2.0).abs() < 1e-9);
        assert!((out[2] - 4.0).abs() < 1e-9);

        let mut spike = vec![0.0; 20];
        spike[1] = 1e14;
        let sm = compute_sma(&spike, 3);
        assert_eq!(sm[10], 0.0, "spike drift leaked: {}", sm[10]);
    }

    #[test]
    fn formula_supports_dotted_names_and_nice_ticks_guards_zero_step() {
        let text = "t,motor_0.spd,motor_1.spd\n0.0,10,4\n0.1,12,7\n";
        let ds = parse_csv(1, text, "m.csv".into(), text.len()).unwrap();
        let diff = eval_formula("motor_0.spd - motor_1.spd", &ds).unwrap();
        assert_eq!(diff, vec![6.0, 5.0]);
        assert_eq!(nice_ticks(1.0, 1.0 + 1e-320, 5), vec![1.0]);
    }

    #[test]
    fn step_response_positive_negative_overdamped_and_flat() {
        // Positive underdamped step: 0 -> 10 with peak 12
        let xs: Vec<f64> = (0..100).map(|i| i as f64 * 0.01).collect();
        let ys: Vec<f64> = xs
            .iter()
            .map(|&t| {
                if t < 0.1 {
                    0.0
                } else {
                    let s = t - 0.1;
                    10.0 * (1.0 - (-8.0 * s).exp() * ((14.0 * s).cos() + 0.5 * (14.0 * s).sin()))
                }
            })
            .collect();
        let r = compute_step_response(&xs, &ys, Some(10.5), 0.02).unwrap();
        assert!((r.y0 - 0.0).abs() < 1e-6);
        assert!((r.y_ss - 10.0).abs() < 0.05);
        assert!(r.rise_time.unwrap() > 0.0);
        assert!(r.overshoot_pct > 5.0, "overshoot={}", r.overshoot_pct);
        assert!(r.settle_time.is_some());
        assert!((r.steady_err.unwrap() - 0.5).abs() < 0.05);

        // Negative step: 100 -> 20
        let ys_neg: Vec<f64> = ys.iter().map(|&v| 100.0 - 8.0 * v).collect();
        let rn = compute_step_response(&xs, &ys_neg, None, 0.05).unwrap();
        assert!(rn.step < -70.0);
        assert!(rn.overshoot_pct > 5.0);
        assert!(rn.rise_time.unwrap() > 0.0);
        assert!(rn.steady_err.is_none());

        // Overdamped step: 0 -> 1, 0% overshoot
        let ys_od: Vec<f64> = xs.iter().map(|&t| 1.0 - (-10.0 * t).exp()).collect();
        let ro = compute_step_response(&xs, &ys_od, None, 0.02).unwrap();
        assert!(ro.overshoot_pct < 0.5, "od overshoot={}", ro.overshoot_pct);

        // Flat signal rejected
        let ys_flat = vec![5.0; 100];
        assert!(compute_step_response(&xs, &ys_flat, None, 0.02).is_err());
    }
}
