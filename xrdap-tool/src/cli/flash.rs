//! `xrdap flash`：经有线 USB 或无线 RadioLink 烧录 STM32F4 固件（.elf / .bin）并回读校验。

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;

use clap::Args;
use xrdap::flash::{self, FlashOptions, FlashPhase};
use xrdap::lang::tr;
use xrdap::trf;

use super::{open_target, CliResult, Conn};

fn parse_addr(s: &str) -> Result<u32, String> {
    let t = s.trim();
    let v = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(h, 16)
    } else {
        t.parse::<u32>()
    }
    .map_err(|_| {
        trf!(
            "Invalid address {t} (use hex like 0x08000000)",
            "地址 {t} 格式不对（例如 0x08000000）"
        )
    })?;
    if !v.is_multiple_of(4) {
        return Err(trf!(
            "Address 0x{v:08X} must be 4-byte aligned",
            "地址 0x{v:08X} 必须按 4 字节对齐"
        ));
    }
    Ok(v)
}

#[derive(Args, Debug, Clone)]
pub struct FlashOpts {
    #[command(flatten)]
    pub conn: Conn,

    /// 固件文件（.elf / .axf / .out / .bin）
    #[arg(value_name = tr("FILE", "文件"), help = tr(
        "Firmware file (.elf, .axf, .out, or .bin)",
        "固件文件（.elf / .axf / .out / .bin）",
    ))]
    pub file: PathBuf,

    /// `.bin` 文件的起始地址（对 ELF 忽略）
    #[arg(long, default_value = "0x08000000", value_parser = parse_addr, help = tr(
        "Load address for .bin files (ignored for ELF)",
        ".bin 文件的烧录起始地址（ELF 文件自动读取 PT_LOAD 物理地址）",
    ))]
    pub addr: u32,

    /// 全片擦除（默认仅擦除固件覆盖到的扇区）
    #[arg(long, help = tr(
        "Erase the entire Flash instead of only touched sectors",
        "全片擦除（默认仅擦除固件覆盖到的扇区）",
    ))]
    pub chip_erase: bool,

    /// 校验通过后不自动复位运行
    #[arg(long, help = tr(
        "Do not reset and run the target after verification passes",
        "校验通过后不自动复位运行目标",
    ))]
    pub no_reset: bool,

    /// 跳过内容未变化的扇区（默认开启，可加 `--no-skip` 强制重写覆盖扇区）
    #[arg(long, help = tr(
        "Force erasing and rewriting touched sectors even if Flash already matches",
        "强制擦除并重写固件覆盖的扇区（默认跳过未变化扇区）",
    ))]
    pub no_skip: bool,

    /// 仅回读校验 Flash 与镜像是否一致，不擦除、不写入
    #[arg(long, help = tr(
        "Verify Flash against the image without erasing or writing",
        "仅回读校验 Flash 与固件镜像是否一致（不擦除、不写入）",
    ))]
    pub verify_only: bool,

    /// 只解析镜像并显示段与 CRC-32，不连接探针
    #[arg(long, help = tr(
        "Parse the image and print segments and CRC-32 without connecting to a probe",
        "仅解析镜像并打印段范围与 CRC-32，不连接探针",
    ))]
    pub dry_run: bool,
}

pub fn cmd_flash(
    opts: &FlashOpts,
    out: &mut dyn Write,
    err: &mut dyn Write,
    stop: &AtomicBool,
) -> CliResult {
    let image = flash::load_image(&opts.file, opts.addr)?;
    let (start, end) = image.addr_range();
    writeln!(
        out,
        "{}",
        trf!(
            "Image: {} ({} segment(s), 0x{start:08X}..0x{end:08X}, {} bytes, CRC32 0x{:08X})",
            "镜像：{}（{} 段，0x{start:08X}..0x{end:08X}，{} 字节，CRC32 0x{:08X}）",
            opts.file.display(),
            image.segments.len(),
            image.total_bytes,
            image.crc32
        )
    )?;
    if opts.dry_run {
        for seg in &image.segments {
            writeln!(
                out,
                "  0x{:08X}..0x{:08X}  ({} bytes)",
                seg.addr,
                seg.addr + seg.data.len() as u32,
                seg.data.len()
            )?;
        }
        return Ok(());
    }

    let mut probe = open_target(&opts.conn.probe, &opts.conn.target, err)?;
    let mut last_phase: Option<FlashPhase> = None;
    let report = if opts.verify_only {
        flash::verify_stm32f4(&mut probe, &image, stop, |p| {
            if last_phase != Some(p.phase) {
                last_phase = Some(p.phase);
                let _ = writeln!(out, "[{:3.0}%] {}", p.fraction * 100.0, p.message);
                let _ = out.flush();
            }
        })?
    } else {
        flash::flash_stm32f4(
            &mut probe,
            &image,
            FlashOptions {
                chip_erase: opts.chip_erase,
                reset_after: !opts.no_reset,
                smart_skip: !opts.no_skip,
            },
            stop,
            |p| {
                if last_phase != Some(p.phase) || p.phase == FlashPhase::Erase {
                    last_phase = Some(p.phase);
                    let _ = writeln!(out, "[{:3.0}%] {}", p.fraction * 100.0, p.message);
                    let _ = out.flush();
                }
            },
        )?
    };
    if report.verify_only {
        writeln!(
            out,
            "{}",
            trf!(
                "PASS: {} ({} KiB), verify-only matched, CRC32 0x{:08X} == 0x{:08X}, {:.2}s",
                "校验通过：{}（{} KiB），仅校验一致，CRC32 0x{:08X} == 0x{:08X}，耗时 {:.2}s",
                report.chip,
                report.flash_kb,
                report.crc32_expected,
                report.crc32_actual,
                report.elapsed.as_secs_f32()
            )
        )?;
    } else {
        let skip_note = if report.sectors_skipped > 0 {
            trf!(
                ", skipped {} unchanged sector(s)",
                "，跳过 {} 个未变化扇区",
                report.sectors_skipped
            )
        } else {
            String::new()
        };
        writeln!(
            out,
            "{}",
            trf!(
                "PASS: {} ({} KiB), erased {} sector(s){}, wrote & verified {} bytes, CRC32 0x{:08X} == 0x{:08X}, {:.2}s{}",
                "校验通过：{}（{} KiB），擦除 {} 扇区{}，写入并校验 {} 字节，CRC32 0x{:08X} == 0x{:08X}，耗时 {:.2}s{}",
                report.chip,
                report.flash_kb,
                report.sectors_erased,
                skip_note,
                report.bytes_written,
                report.crc32_expected,
                report.crc32_actual,
                report.elapsed.as_secs_f32(),
                if report.reset_done {
                    tr(", reset and running", "，已复位运行")
                } else {
                    ""
                }
            )
        )?;
    }
    Ok(())
}
