//! 界面用到的数据类型：找到的探针、监视项、变量表的行、CSV 录制、共享状态。

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use xrdap::discover::{ProbeEntry, SerialPortInfo};
use xrdap::expr::Target;
use xrdap::lang::tr;

use super::series::Series;

/// 曲线最多保留的时长和点数（每条）
pub(super) const KEEP_S: f64 = 120.0;
pub(super) const MAX_POINTS: usize = 500_000;

/// 后台查找的结果：找到的探针，和没有打开检查的其他串口。
#[derive(Default)]
pub(super) struct Found {
    pub(super) probes: Vec<ProbeEntry>,
    pub(super) others: Vec<SerialPortInfo>,
}

pub(super) struct Watch {
    pub(super) id: u64,
    pub(super) target: Target,
    pub(super) div: u16,
    pub(super) show: bool,
    pub(super) latest: Option<Vec<u8>>,
    pub(super) failed: bool,
    pub(super) write_text: String,
    pub(super) note: String,
    pub(super) series: Series,
    /// 曲线的数据通道（ch0–ch3 依次循环），颜色随主题取
    pub(super) channel: usize,
    /// 画在第几张图（1 起）
    pub(super) chart: u8,
    /// 当前值最近一次变化的时刻，用来高亮
    pub(super) changed_at: Option<Instant>,
}

/// 实时衍生曲线的二元运算。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MathOp {
    Sub,
    AbsSub,
    Add,
}

impl MathOp {
    pub const ALL: [MathOp; 3] = [MathOp::Sub, MathOp::AbsSub, MathOp::Add];

    pub fn symbol(self) -> &'static str {
        match self {
            MathOp::Sub => "A − B",
            MathOp::AbsSub => "|A − B|",
            MathOp::Add => "A + B",
        }
    }

    pub fn apply(self, a: f64, b: f64) -> f64 {
        match self {
            MathOp::Sub => a - b,
            MathOp::AbsSub => (a - b).abs(),
            MathOp::Add => a + b,
        }
    }

    pub fn label(self, a: &str, b: &str) -> String {
        match self {
            MathOp::Sub => format!("{a} − {b}"),
            MathOp::AbsSub => format!("|{a} − {b}|"),
            MathOp::Add => format!("{a} + {b}"),
        }
    }
}

/// 实时调试中基于监视曲线计算的衍生曲线（两线求差或自定义公式表达式）。
pub(super) struct DerivedCurve {
    pub(super) id: u64,
    pub(super) name: String,
    pub(super) a_id: u64,
    pub(super) b_id: u64,
    pub(super) op: MathOp,
    /// 若为 `Some(expr)`，则按 `csv_viewer::analysis::eval_formula` 在实时快照上求值。
    pub(super) expr: Option<String>,
    pub(super) chart: u8,
    pub(super) show: bool,
    pub(super) channel: usize,
}

/// 变量面板里打开的一棵成员树。
pub(super) struct VarTree {
    /// 根变量的表达式，也是窗口标题
    pub(super) path: String,
    /// 根的变量地址，悬停时显示
    pub(super) addr: u64,
    /// 根的类型
    pub(super) ty: xrdap::types::TypeId,
    pub(super) open: bool,
    /// 只显示路径里含这段文字的节点
    pub(super) filter: String,
    /// 上次筛选的结果；筛选文字不变时不再遍历整棵树
    pub(super) matches: Option<TreeMatches>,
    /// 已勾选、准备批量添加的表达式
    pub(super) selected: BTreeSet<String>,
    /// 添加时放入第几张图（1..=MAX_CHARTS）
    pub(super) chart: u8,
    /// 添加时是否默认勾选画曲线（指针本身仍按规则默认不画）
    pub(super) plot: bool,
}

impl VarTree {
    pub(super) fn new(path: String, addr: u64, ty: xrdap::types::TypeId) -> Self {
        Self {
            path,
            addr,
            ty,
            open: true,
            filter: String::new(),
            matches: None,
            selected: BTreeSet::new(),
            chart: 1,
            plot: true,
        }
    }
}

/// 成员树按一段文字筛选出的一条结果。
#[derive(Debug)]
pub(super) struct MatchRow {
    pub(super) path: String,
    pub(super) tyname: String,
    pub(super) leaf: bool,
    pub(super) is_pointer: bool,
    /// 相对根对象或最近一次指针解引用的偏移（字节）
    pub(super) offset: Option<u64>,
    pub(super) via_pointer: bool,
}

/// 成员树按一段文字筛选出的节点。
pub(super) struct TreeMatches {
    /// 筛选用的文字（小写）
    pub(super) needle: String,
    pub(super) rows: Vec<MatchRow>,
    /// 有数组超过展开上限，只搜了前面的元素
    pub(super) clipped: bool,
}

pub(super) struct VarRow {
    pub(super) name: String,
    pub(super) lower: String,
    pub(super) addr: u64,
    pub(super) ty: String,
    /// 类型在符号表里的编号，展开成员树时用
    pub(super) ty_id: xrdap::types::TypeId,
    /// 是结构体、类、数组或指向结构体的指针，可以打开成员树
    pub(super) expandable: bool,
    /// 是指针类型（展开时使用 `->`）
    pub(super) is_pointer: bool,
    pub(super) size: Option<u64>,
    /// 定义在 HAL、CMSIS、RTOS、C 库等第三方代码里
    pub(super) system: bool,
}

/// 按编译单元路径和变量名粗略判断是不是第三方代码（HAL、CMSIS、RTOS、中间件、C 库）的变量。
pub(super) fn is_system_var(name: &str, unit: &str) -> bool {
    let u = unit.replace('\\', "/").to_ascii_lowercase();
    const UNIT_MARKS: &[&str] = &[
        "drivers/",
        "middlewares/",
        "cmsis",
        "_hal",
        "hal_",
        "freertos",
        "/rtos",
        "rt-thread",
        "lwip",
        "usb_device",
        "usbd_",
        "fatfs",
        "newlib",
        "picolibc",
        "libc",
        "libgcc",
        "/arm-none-eabi/",
        "startup_",
        "syscalls",
        "sysmem",
        "system_stm32",
        "segger",
    ];
    name.starts_with("__")
        || matches!(name, "errno" | "_impure_ptr" | "environ")
        || UNIT_MARKS.iter().any(|m| u.contains(m))
}

/// 正在录制的 CSV。一行一行交给写文件的线程，界面线程不碰文件。
pub(super) struct Csv {
    pub(super) path: PathBuf,
    pub(super) rows: u64,
    /// 从这个电脑时间（Unix 微秒）起的帧才写。选文件时对话框挡住界面，期间积压的帧不算
    pub(super) start_unix_us: i64,
    lines: Sender<String>,
    writer: JoinHandle<io::Result<()>>,
}

/// 净化 CSV 文件名前缀：去掉末尾 `.csv` 和 Windows 非法字符，空时回退为 `xrdap`。
pub(super) fn sanitize_csv_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed
        .strip_suffix(".csv")
        .or_else(|| trimmed.strip_suffix(".CSV"))
        .unwrap_or(trimmed);
    let cleaned: String = base
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_end_matches('.').to_string();
    if cleaned.is_empty() {
        "xrdap".into()
    } else {
        cleaned
    }
}

/// 生成本地时间戳字符串 `YYYYMMDD_HHMMSS`。
pub(super) fn local_timestamp_compact() -> String {
    #[cfg(windows)]
    {
        #[repr(C)]
        struct SystemTime {
            year: u16,
            month: u16,
            day_of_week: u16,
            day: u16,
            hour: u16,
            minute: u16,
            second: u16,
            milliseconds: u16,
        }
        extern "system" {
            fn GetLocalTime(lp_system_time: *mut SystemTime);
        }
        let mut st = SystemTime {
            year: 0,
            month: 0,
            day_of_week: 0,
            day: 0,
            hour: 0,
            minute: 0,
            second: 0,
            milliseconds: 0,
        };
        unsafe {
            GetLocalTime(&mut st);
        }
        format!(
            "{:04}{:02}{:02}_{:02}{:02}{:02}",
            st.year, st.month, st.day, st.hour, st.minute, st.second
        )
    }
    #[cfg(not(windows))]
    {
        // 非 Windows 平台零依赖回退：使用 UTC 时间戳
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!(
            "{y:04}{m:02}{d:02}_{:02}{:02}{:02}",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        )
    }
}

/// 在 `dir` 下生成一个不与现有文件重名的 CSV 路径（用于预览或对话框默认文件名）。
pub(super) fn unique_csv_path(dir: &Path, stem: &str) -> PathBuf {
    let first = dir.join(format!("{stem}.csv"));
    if !first.exists() {
        return first;
    }
    for n in 2u32..=99_999 {
        let cand = dir.join(format!("{stem}_{n}.csv"));
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{stem}_{}.csv", super::widgets::unix_us_now()))
}

/// 若 `target` 已存在则自动追加 `_2`、`_3`……，并用 `create_new(true)` 原子创建文件，防止覆盖。
pub(super) fn create_unique_csv_file(target: &Path) -> io::Result<(File, PathBuf)> {
    let dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(dir)?;
    let stem = target
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("xrdap");
    let ext = target
        .extension()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("csv");

    for n in 1u32..=99_999 {
        let name = if n == 1 {
            format!("{stem}.{ext}")
        } else {
            format!("{stem}_{n}.{ext}")
        };
        let cand = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&cand) {
            Ok(f) => return Ok((f, cand)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    let fallback = dir.join(format!("{stem}_{}.{ext}", super::widgets::unix_us_now()));
    let f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&fallback)?;
    Ok((f, fallback))
}

impl Csv {
    /// 开始录制：原子创建不重名的文件，写文件的线程先写表头。
    pub(super) fn start(path: &Path, header: String, start_unix_us: i64) -> io::Result<Self> {
        let (file, actual_path) = create_unique_csv_file(path)?;
        let (lines, rx) = channel::<String>();
        let writer = std::thread::spawn(move || {
            let mut out = BufWriter::new(file);
            writeln!(out, "{header}")?;
            for line in rx {
                writeln!(out, "{line}")?;
            }
            out.flush()
        });
        Ok(Self {
            path: actual_path,
            rows: 0,
            start_unix_us,
            lines,
            writer,
        })
    }

    /// 交一行出去；写文件的线程已经因为出错退出时返回 false。
    pub(super) fn push(&mut self, line: String) -> bool {
        self.rows += 1;
        self.lines.send(line).is_ok()
    }

    /// 结束录制，等写文件的线程写完，返回写了多少行或出错的原因。
    pub(super) fn finish(self) -> io::Result<u64> {
        drop(self.lines);
        match self.writer.join() {
            Ok(r) => r.map(|()| self.rows),
            Err(_) => Err(io::Error::other(tr(
                "the file writer thread exited abnormally",
                "写文件的线程异常退出",
            ))),
        }
    }
}

/// 共享为 USB DAP 的界面状态。
pub(super) struct ShareState {
    pub(super) attach: String,
    pub(super) device: String,
    pub(super) client: Option<SocketAddr>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_var_guess() {
        assert!(is_system_var(
            "hspi1",
            "../Drivers/STM32G4xx_HAL_Driver/Src/stm32g4xx_hal_spi.c"
        ));
        assert!(is_system_var(
            "pxCurrentTCB",
            r"Middlewares\Third_Party\FreeRTOS\Source\tasks.c"
        ));
        assert!(is_system_var(
            "__malloc_av_",
            "newlib/libc/stdlib/mallocr.c"
        ));
        assert!(!is_system_var("motor", "Core/Src/main.c"));
        assert!(!is_system_var("pid_cfg", "User/app/pid.cpp"));
    }

    #[test]
    fn csv_prefix_sanitizes_invalid_chars() {
        assert_eq!(sanitize_csv_prefix(""), "xrdap");
        assert_eq!(sanitize_csv_prefix("  run:01/a*.csv  "), "run_01_a_");
        assert_eq!(sanitize_csv_prefix("..."), "xrdap");
        assert_eq!(sanitize_csv_prefix("power_log"), "power_log");
    }

    #[test]
    fn csv_auto_rename_never_overwrites() {
        let dir = std::env::temp_dir().join(format!(
            "xrdap_csv_test_{}_{}",
            std::process::id(),
            super::super::widgets::unix_us_now()
        ));
        let target = dir.join("log_20261224_032000.csv");
        let (mut f1, p1) = create_unique_csv_file(&target).unwrap();
        writeln!(f1, "first").unwrap();
        drop(f1);

        let pred = unique_csv_path(&dir, "log_20261224_032000");
        assert!(pred.ends_with("log_20261224_032000_2.csv"), "{pred:?}");

        let (mut f2, p2) = create_unique_csv_file(&target).unwrap();
        writeln!(f2, "second").unwrap();
        drop(f2);

        let (mut f3, p3) = create_unique_csv_file(&target).unwrap();
        writeln!(f3, "third").unwrap();
        drop(f3);

        assert!(p1.ends_with("log_20261224_032000.csv"));
        assert!(p2.ends_with("log_20261224_032000_2.csv"));
        assert!(p3.ends_with("log_20261224_032000_3.csv"));
        assert_eq!(fs::read_to_string(&p1).unwrap().trim(), "first");
        assert_eq!(fs::read_to_string(&p2).unwrap().trim(), "second");
        assert_eq!(fs::read_to_string(&p3).unwrap().trim(), "third");
        let _ = fs::remove_dir_all(&dir);
    }
}
