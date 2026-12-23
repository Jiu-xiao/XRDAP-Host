//! CSV 解析与通用数据结构：自动识别分隔符、表头、注释行、引号字段与默认 X 轴，
//! 并提供像素列 min/max 包络抽稀算法以流畅绘制数十万行数据。

use std::path::Path;

/// 解析后的一列数据。
#[derive(Debug, Clone)]
pub struct ColumnData {
    pub index: usize,
    pub name: String,
    pub short_name: String,
    pub values: Vec<f64>,
    pub valid_count: usize,
    pub is_numeric: bool,
}

/// 一个已加载的 CSV 数据集。
#[derive(Debug, Clone)]
pub struct Dataset {
    pub id: u64,
    pub name: String,
    pub path: Option<String>,
    pub size: usize,
    pub rows: usize,
    pub delim: char,
    pub columns: Vec<ColumnData>,
    /// `-1`（`None`）表示使用行号 `0..rows` 作为 X 轴。
    pub x_col: Option<usize>,
    pub x_arr: Vec<f64>,
    pub is_monotonic_x: bool,
}

impl Dataset {
    /// 刷新 X 轴数组与单调性标记。
    pub fn refresh_x(&mut self) {
        if let Some(ci) = self.x_col.filter(|&c| c < self.columns.len()) {
            self.x_arr = self.columns[ci].values.clone();
        } else {
            self.x_arr = (0..self.rows).map(|i| i as f64).collect();
        }
        let mut mono = true;
        for w in self.x_arr.windows(2) {
            if !w[0].is_finite() || !w[1].is_finite() || w[1] < w[0] {
                mono = false;
                break;
            }
        }
        self.is_monotonic_x = mono;
    }

    /// 返回 `[x0, x1]` 区间对应的行索引闭区间 `(i0, i1)`（非单调时返回全范围）。
    pub fn range_indices(&self, x0: f64, x1: f64) -> (usize, usize) {
        if self.rows == 0 {
            return (0, 0);
        }
        if !self.is_monotonic_x {
            return (0, self.rows - 1);
        }
        let lo = lower_bound(&self.x_arr, x0).saturating_sub(1);
        let hi = lower_bound(&self.x_arr, x1).min(self.rows - 1);
        (lo, hi.max(lo))
    }
}

/// 截短列名（如 `XRobotMain::powercontrol_0.chassis_power` -> `powercontrol_0.chassis_power`）。
pub fn short_col_name(name: &str) -> String {
    let s = name.trim();
    if let Some((_, tail)) = s.rsplit_once("::") {
        if !tail.is_empty() {
            return tail.to_string();
        }
    }
    s.to_string()
}

pub fn lower_bound(arr: &[f64], val: f64) -> usize {
    let (mut lo, mut hi) = (0usize, arr.len());
    while lo < hi {
        let mid = (lo + hi) / 2;
        if arr[mid] < val {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub fn nearest_index(x_arr: &[f64], mono: bool, target: f64) -> Option<usize> {
    let n = x_arr.len();
    if n == 0 {
        return None;
    }
    if !mono {
        let mut best = 0;
        let mut best_d = f64::INFINITY;
        for (i, &x) in x_arr.iter().enumerate() {
            let d = (x - target).abs();
            if d < best_d {
                best_d = d;
                best = i;
            }
        }
        return Some(best);
    }
    let i = lower_bound(x_arr, target);
    if i == 0 {
        Some(0)
    } else if i >= n {
        Some(n - 1)
    } else if (x_arr[i] - target).abs() < (x_arr[i - 1] - target).abs() {
        Some(i)
    } else {
        Some(i - 1)
    }
}

pub fn split_csv_line(line: &str, delim: char) -> Vec<String> {
    if delim == ' ' {
        return line.split_whitespace().map(str::to_string).collect();
    }
    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let len = bytes.len();
    while i <= len {
        if i < len && bytes[i] == b'"' {
            i += 1;
            let mut field = String::new();
            while i < len {
                if bytes[i] == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        field.push('"');
                        i += 2;
                    } else {
                        i += 1;
                        break;
                    }
                } else if let Some(ch) = line[i..].chars().next() {
                    field.push(ch);
                    i += ch.len_utf8();
                } else {
                    break;
                }
            }
            while i < len {
                let ch = line[i..].chars().next().unwrap_or(delim);
                if ch == delim {
                    break;
                }
                i += ch.len_utf8();
            }
            out.push(field.trim().to_string());
            if i < len {
                let ch = line[i..].chars().next().unwrap_or(delim);
                if ch == delim {
                    i += ch.len_utf8();
                    continue;
                }
            }
            break;
        }
        let rest = &line[i..];
        if let Some(rel) = rest.find(delim) {
            out.push(rest[..rel].trim().to_string());
            i += rel + delim.len_utf8();
        } else {
            out.push(rest.trim().to_string());
            break;
        }
    }
    out
}

pub fn parse_numeric(token: &str) -> f64 {
    let t = token.trim();
    if t.is_empty() || matches!(t, "null" | "NULL" | "None") {
        return f64::NAN;
    }
    let low = t.to_ascii_lowercase();
    if matches!(low.as_str(), "nan" | "inf" | "-inf" | "+inf") {
        return f64::NAN;
    }
    match t.parse::<f64>() {
        Ok(v) if v.is_finite() => {
            if v == 0.0 {
                0.0
            } else {
                v
            }
        }
        _ => f64::NAN,
    }
}

pub fn detect_delimiter(sample_lines: &[&str]) -> char {
    let cands = [',', '\t', ';'];
    let mut best = ',';
    let mut best_score: i32 = -1;
    for d in cands {
        let mut min_c = usize::MAX;
        let mut max_c = 0usize;
        for l in sample_lines {
            let c = split_csv_line(l, d).len();
            min_c = min_c.min(c);
            max_c = max_c.max(c);
        }
        if max_c <= 1 {
            continue;
        }
        let score = (min_c as i32) * 10 - ((max_c - min_c) as i32) * 3;
        if score > best_score {
            best_score = score;
            best = d;
        }
    }
    if best_score < 0 && !sample_lines.is_empty() {
        let all_multi = sample_lines
            .iter()
            .all(|l| split_csv_line(l, ' ').len() > 1);
        if all_multi {
            return ' ';
        }
    }
    best
}

fn is_preferred_x(short_name: &str) -> Option<usize> {
    let low = short_name.to_ascii_lowercase();
    if low == "t" {
        return Some(0);
    }
    if low == "time" {
        return Some(1);
    }
    if matches!(
        low.as_str(),
        "time_s" | "time.s" | "time_sec" | "time_ms" | "time_us" | "times" | "timems" | "timeus"
    ) {
        return Some(2);
    }
    if low.starts_with("elapsed") {
        return Some(3);
    }
    if low == "timestamp" {
        return Some(4);
    }
    if matches!(low.as_str(), "sample_tick" | "sample.tick") {
        return Some(5);
    }
    if low == "tick" {
        return Some(6);
    }
    if matches!(low.as_str(), "host_time" | "host.time") {
        return Some(7);
    }
    if low == "x" {
        return Some(8);
    }
    None
}

pub fn load_csv_path(id: u64, path: &Path) -> Result<Dataset, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取 {} 失败：{e}", path.display()))?;
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("data.csv")
        .to_string();
    let size = bytes.len();
    let text = decode_utf8_bom(&bytes);
    let mut ds = parse_csv(id, &text, name, size)?;
    ds.path = Some(path.display().to_string());
    Ok(ds)
}

pub fn decode_utf8_bom(bytes: &[u8]) -> String {
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(body).into_owned()
}

pub fn parse_csv(
    id: u64,
    text: &str,
    file_name: String,
    file_size: usize,
) -> Result<Dataset, String> {
    let mut sample: Vec<&str> = Vec::with_capacity(12);
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        sample.push(trimmed);
        if sample.len() >= 12 {
            break;
        }
    }
    if sample.is_empty() {
        return Err("文件为空或没有有效数据行".into());
    }

    let delim = detect_delimiter(&sample);
    let first_fields = split_csv_line(sample[0], delim);
    let second_fields = if sample.len() > 1 {
        split_csv_line(sample[1], delim)
    } else {
        first_fields.clone()
    };
    let num0 = first_fields
        .iter()
        .filter(|t| parse_numeric(t).is_finite())
        .count();
    let num1 = second_fields
        .iter()
        .filter(|t| parse_numeric(t).is_finite())
        .count();
    let has_header = num0 < (first_fields.len() * 6 / 10).max(1) || (num0 == 0 && num1 > 0);

    let mut col_names: Vec<String> = if has_header {
        first_fields
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if s.is_empty() {
                    format!("col_{i}")
                } else {
                    s.clone()
                }
            })
            .collect()
    } else {
        (0..first_fields.len())
            .map(|i| format!("col_{i}"))
            .collect()
    };
    while col_names.len() > 1
        && has_header
        && first_fields
            .get(col_names.len() - 1)
            .is_some_and(String::is_empty)
        && second_fields.len() < col_names.len()
    {
        col_names.pop();
    }
    let num_cols = col_names.len();
    let mut bufs: Vec<Vec<f64>> = (0..num_cols).map(|_| Vec::new()).collect();
    let mut valid = vec![0usize; num_cols];
    let mut rows = 0usize;
    let mut skipped_header = !has_header;

    for raw in text.lines() {
        let trimmed_start = raw.trim_start();
        if trimmed_start.is_empty()
            || trimmed_start.starts_with('#')
            || trimmed_start.starts_with("//")
        {
            continue;
        }
        if !skipped_header {
            skipped_header = true;
            continue;
        }
        let fields = split_csv_line(raw, delim);
        for c in 0..num_cols {
            let v = fields.get(c).map_or(f64::NAN, |s| parse_numeric(s));
            bufs[c].push(v);
            if v.is_finite() {
                valid[c] += 1;
            }
        }
        rows += 1;
    }

    if rows == 0 {
        return Err("未解析出任何数据行".into());
    }

    let columns: Vec<ColumnData> = col_names
        .into_iter()
        .zip(bufs)
        .zip(valid)
        .enumerate()
        .map(|(index, ((name, values), valid_count))| ColumnData {
            index,
            short_name: short_col_name(&name),
            name,
            values,
            valid_count,
            is_numeric: valid_count > 0,
        })
        .collect();

    // 选择默认 X 列
    let mut x_col: Option<usize> = columns
        .iter()
        .filter(|c| c.is_numeric && c.valid_count == rows)
        .filter_map(|c| is_preferred_x(&c.short_name).map(|prio| (prio, c.index)))
        .min_by_key(|&(prio, idx)| (prio, idx))
        .map(|(_, idx)| idx);

    if x_col.is_none() {
        if let Some(c) = columns.first() {
            if c.is_numeric && c.valid_count == rows {
                let sample_n = rows.min(5000);
                let mono = c.values[..sample_n].windows(2).all(|w| w[1] >= w[0]);
                if mono && c.values[rows - 1] > c.values[0] {
                    x_col = Some(0);
                }
            }
        }
    }

    let mut ds = Dataset {
        id,
        name: file_name,
        path: None,
        size: file_size,
        rows,
        delim,
        columns,
        x_col,
        x_arr: Vec::new(),
        is_monotonic_x: true,
    };
    ds.refresh_x();
    Ok(ds)
}

/// 生成供单元测试或快速演示用的示例数据集（含正弦、方波与噪声）。
pub fn sample_dataset(id: u64) -> Dataset {
    let rows = 4000usize;
    let mut t = Vec::with_capacity(rows);
    let mut ref_sig = Vec::with_capacity(rows);
    let mut meas = Vec::with_capacity(rows);
    let mut err = Vec::with_capacity(rows);
    for i in 0..rows {
        let x = i as f64 * 0.001;
        let r = if ((x * 1.0) as u32).is_multiple_of(2) {
            1.0
        } else {
            -1.0
        };
        let y = r * (1.0 - (-((x % 1.0) * 10.0)).exp())
            + 0.12 * (2.0 * std::f64::consts::PI * 25.0 * x).sin()
            + 0.04 * (2.0 * std::f64::consts::PI * 120.0 * x).sin();
        t.push(x);
        ref_sig.push(r);
        meas.push(y);
        err.push(r - y);
    }
    let columns = vec![
        ColumnData {
            index: 0,
            name: "time_s".into(),
            short_name: "time_s".into(),
            values: t,
            valid_count: rows,
            is_numeric: true,
        },
        ColumnData {
            index: 1,
            name: "target".into(),
            short_name: "target".into(),
            values: ref_sig,
            valid_count: rows,
            is_numeric: true,
        },
        ColumnData {
            index: 2,
            name: "feedback".into(),
            short_name: "feedback".into(),
            values: meas,
            valid_count: rows,
            is_numeric: true,
        },
        ColumnData {
            index: 3,
            name: "error".into(),
            short_name: "error".into(),
            values: err,
            valid_count: rows,
            is_numeric: true,
        },
    ];
    let mut ds = Dataset {
        id,
        name: "sample.csv".into(),
        path: None,
        size: 0,
        rows,
        delim: ',',
        columns,
        x_col: Some(0),
        x_arr: Vec::new(),
        is_monotonic_x: true,
    };
    ds.refresh_x();
    ds
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xrdap_style_csv_with_comments_and_quotes() {
        let text = "\
# comment line
time_s,XRobotMain::powercontrol_0.p_in,\"motor,spd\"
0.000,10.5,100
0.001,12.0,110
0.002,11.0,105
";
        let ds = parse_csv(1, text, "xrdap.csv".into(), text.len()).unwrap();
        assert_eq!(ds.rows, 3);
        assert_eq!(ds.delim, ',');
        assert_eq!(ds.x_col, Some(0));
        assert_eq!(ds.columns[1].short_name, "powercontrol_0.p_in");
        assert_eq!(ds.columns[2].name, "motor,spd");
        assert_eq!(ds.columns[2].values, vec![100.0, 110.0, 105.0]);
        assert!(ds.is_monotonic_x);
    }

    #[test]
    fn parses_headerless_tsv() {
        let text = "0.0\t1.5\t2.5\n0.1\t2.0\t3.0\n0.2\t2.5\t3.5\n";
        let ds = parse_csv(2, text, "data.tsv".into(), text.len()).unwrap();
        assert_eq!(ds.delim, '\t');
        assert_eq!(ds.rows, 3);
        assert_eq!(ds.columns[0].name, "col_0");
        assert_eq!(ds.x_col, Some(0));
    }
}
