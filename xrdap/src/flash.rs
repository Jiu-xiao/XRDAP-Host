//! STM32F4 内置 Flash 烧录与回读校验（直接经 CMSIS-DAP `DAP_TransferBlock` 执行，
//! 无需安装 OpenOCD / probe-rs，有线 USB 和无线 RadioLink 均可使用）。
//!
//! Built-in STM32F4 Flash programming and read-back verification over CMSIS-DAP
//! `DAP_TransferBlock`, working identically over wired USB and wireless RadioLink.

#[cfg(feature = "elf")]
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::cortex::{self, AfterReset};
use crate::dap::Probe;
use crate::lang::tr;
use crate::trf;
use crate::{Error, Result};

/// 默认 Flash 起始地址。
pub const FLASH_BASE_ADDR: u32 = 0x0800_0000;

/// 每次 `DAP_TransferBlock` 默认最多传输的 32 位字数（128 字 = 512 字节）。
/// 可完整放入单帧 1024 字节 DAP 包与单帧 RadioLink 报文，兼顾吞吐和进度刷新。
const BLOCK_WORDS: usize = 128;
/// 编程期间临时提高 SWD WAIT 重试次数，避免 STM32F4 字写入等待被误判成失败。
const FLASH_WAIT_RETRY: u16 = 4000;
const DEFAULT_WAIT_RETRY: u16 = 100;
/// 无线/SWD 瞬态块读写故障时的最大尝试次数（含首次）。
const MAX_BLOCK_RETRIES: usize = 3;
/// 合并相邻 `PT_LOAD` 段时允许用 `0xFF` 填充的最大间隙。
const MAX_MERGE_GAP: u32 = 4096;

/// Cortex-M4 / STM32F4 调试与 Flash 控制器寄存器。
const DBGMCU_IDCODE: u32 = 0xE004_2000;
/// `FLASHSIZE` 是 16 位寄存器（位于 `0x1FFF_7A22`），按 4 字节对齐读 `0x1FFF_7A20` 取高 16 位。
const STM32F4_FLASHSIZE_WORD: u32 = 0x1FFF_7A20;

const FLASH_ACR: u32 = 0x4002_3C00;
const FLASH_KEYR: u32 = 0x4002_3C04;
const FLASH_SR: u32 = 0x4002_3C0C;
const FLASH_CR: u32 = 0x4002_3C10;
const FLASH_OPTCR: u32 = 0x4002_3C14;

const FLASH_KEY1: u32 = 0x4567_0123;
const FLASH_KEY2: u32 = 0xCDEF_89AB;

const ACR_ICEN: u32 = 1 << 9;
const ACR_DCEN: u32 = 1 << 10;
const ACR_ICRST: u32 = 1 << 11;
const ACR_DCRST: u32 = 1 << 12;

const SR_EOP: u32 = 1 << 0;
const SR_BSY: u32 = 1 << 16;
const SR_ERR_F407: u32 = (1 << 1) | (1 << 4) | (1 << 5) | (1 << 6) | (1 << 7);
const SR_ERR_F42X: u32 = SR_ERR_F407 | (1 << 8);

const CR_PG: u32 = 1 << 0;
const CR_SER: u32 = 1 << 1;
const CR_MER: u32 = 1 << 2;
const CR_MER1: u32 = 1 << 15;
const CR_SNB_SHIFT: u32 = 3;
const CR_PSIZE_X32: u32 = 2 << 8;
const CR_STRT: u32 = 1 << 16;
const CR_LOCK: u32 = 1 << 31;

/// 一个待烧录的连续内存块（已按 4 字节对齐填充 `0xFF`）。
#[derive(Debug, Clone)]
pub struct FlashSegment {
    /// 起始物理地址（4 字节对齐）。
    pub addr: u32,
    /// 数据字节（长度是 4 的倍数）。
    pub data: Vec<u8>,
}

/// 解析后的固件镜像。
#[derive(Debug, Clone)]
pub struct FlashImage {
    /// 按地址排序并合并小间隙后的段。
    pub segments: Vec<FlashSegment>,
    /// 总写入字节数（含 4 字节对齐填充和段间 `0xFF` 间隙）。
    pub total_bytes: usize,
    /// 所有段串联计算的 IEEE CRC-32。
    pub crc32: u32,
}

impl FlashImage {
    /// 从原始段列表构造镜像：按地址排序、合并 <= 4 KiB 间隙、补齐到 4 字节对齐。
    pub fn from_segments(mut raw: Vec<(u32, Vec<u8>)>) -> Result<Self> {
        raw.retain(|(_, data)| !data.is_empty());
        if raw.is_empty() {
            return Err(Error::usage(tr(
                "The firmware image contains no loadable data",
                "固件镜像里没有可烧录的数据",
            )));
        }
        raw.sort_by_key(|(addr, _)| *addr);

        let mut merged: Vec<FlashSegment> = Vec::new();
        for (addr, data) in raw {
            let start = addr & !3;
            let lead = (addr - start) as usize;
            let mut padded = Vec::with_capacity(lead + data.len() + 3);
            padded.resize(lead, 0xFF);
            padded.extend_from_slice(&data);
            while padded.len() % 4 != 0 {
                padded.push(0xFF);
            }

            if let Some(last) = merged.last_mut() {
                let last_end = last
                    .addr
                    .checked_add(last.data.len() as u32)
                    .ok_or_else(|| {
                        Error::usage(tr("Firmware segment address overflow", "固件段地址溢出"))
                    })?;
                if start < last_end {
                    let overlap = (last_end - start) as usize;
                    if overlap >= padded.len() {
                        // 完全重叠时直接覆盖对应字节（非 0xFF 部分）
                        let off = (start - last.addr) as usize;
                        for (i, &b) in padded.iter().enumerate() {
                            if b != 0xFF {
                                last.data[off + i] = b;
                            }
                        }
                    } else {
                        let off = (start - last.addr) as usize;
                        for (i, &b) in padded[..overlap].iter().enumerate() {
                            if b != 0xFF {
                                last.data[off + i] = b;
                            }
                        }
                        last.data.extend_from_slice(&padded[overlap..]);
                    }
                    continue;
                }
                let gap = start - last_end;
                if gap <= MAX_MERGE_GAP {
                    last.data.resize(last.data.len() + gap as usize, 0xFF);
                    last.data.extend_from_slice(&padded);
                    continue;
                }
            }
            merged.push(FlashSegment {
                addr: start,
                data: padded,
            });
        }

        let total_bytes = merged.iter().map(|s| s.data.len()).sum();
        let mut crc = Crc32::new();
        for s in &merged {
            crc.update(&s.data);
        }
        Ok(Self {
            segments: merged,
            total_bytes,
            crc32: crc.finish(),
        })
    }

    /// 镜像覆盖的最小起止地址 `[min_addr, max_end)`。
    pub fn addr_range(&self) -> (u32, u32) {
        let first = self.segments.first().map(|s| s.addr).unwrap_or(0);
        let last = self
            .segments
            .last()
            .map(|s| s.addr.saturating_add(s.data.len() as u32))
            .unwrap_or(0);
        (first, last)
    }
}

/// 从 `.elf` / `.axf` / `.out` 或 `.bin` 文件加载待烧录镜像。
/// 对 ELF 使用 `PT_LOAD` 段的物理地址 `p_paddr`（兼容 `.data` / CCMRAM 的 Flash LMA）。
#[cfg(feature = "elf")]
pub fn load_image(path: &Path, bin_base: u32) -> Result<FlashImage> {
    let bytes = std::fs::read(path).map_err(|e| {
        Error::usage(trf!(
            "Cannot read {}: {e}",
            "读不了 {}：{e}",
            path.display()
        ))
    })?;
    let is_bin = path
        .extension()
        .and_then(|s| s.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
    if is_bin {
        if !bin_base.is_multiple_of(4) {
            return Err(Error::usage(trf!(
                "Binary base address 0x{bin_base:08X} must be 4-byte aligned",
                "BIN 起始地址 0x{bin_base:08X} 必须按 4 字节对齐"
            )));
        }
        return FlashImage::from_segments(vec![(bin_base, bytes)]);
    }
    load_elf_bytes(&bytes)
}

#[cfg(feature = "elf")]
pub(crate) fn load_elf_bytes(bytes: &[u8]) -> Result<FlashImage> {
    use object::elf::PT_LOAD;
    use object::read::elf::{ElfFile32, ProgramHeader};
    use object::Endianness;

    let elf = ElfFile32::<Endianness>::parse(bytes).map_err(|e| {
        Error::usage(trf!(
            "Not a valid 32-bit ELF file: {e}",
            "不是有效的 32 位 ELF 文件：{e}"
        ))
    })?;
    let endian = elf.endian();
    let mut segs = Vec::new();
    for ph in elf.elf_program_headers() {
        if ph.p_type(endian) != PT_LOAD {
            continue;
        }
        let filesz = ph.p_filesz(endian) as usize;
        if filesz == 0 {
            continue;
        }
        let paddr = ph.p_paddr(endian);
        let vaddr = ph.p_vaddr(endian);
        let addr = if paddr != 0 { paddr } else { vaddr };
        let data = ph.data(endian, bytes).map_err(|_| {
            Error::usage(tr(
                "ELF PT_LOAD segment data is truncated",
                "ELF 的 PT_LOAD 段数据不完整",
            ))
        })?;
        segs.push((addr, data.to_vec()));
    }
    FlashImage::from_segments(segs)
}

/// 烧录选项。
#[derive(Debug, Clone, Copy)]
pub struct FlashOptions {
    /// 全片擦除（否则仅擦除镜像覆盖到的扇区）。
    pub chip_erase: bool,
    /// 校验 100% 通过后复位并运行目标内核。
    pub reset_after: bool,
    /// 擦除前先逐扇区比对 Flash，内容完全一致的扇区直接跳过擦除与写入（仅非全片擦除时生效）。
    pub smart_skip: bool,
}

impl Default for FlashOptions {
    fn default() -> Self {
        Self {
            chip_erase: false,
            reset_after: true,
            smart_skip: true,
        }
    }
}

/// 烧录阶段。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlashPhase {
    /// 停机并识别 MCU / Flash 容量。
    Identify,
    /// 擦除扇区或全片擦除。
    Erase,
    /// 写入 Flash。
    Program,
    /// 回读校验与 CRC-32 比对。
    Verify,
    /// 校验通过后复位运行。
    Reset,
}

/// 实时进度回调数据。
#[derive(Debug, Clone)]
pub struct FlashProgress {
    pub phase: FlashPhase,
    /// 0.0..=1.0
    pub fraction: f32,
    pub message: String,
}

/// 烧录与校验成功后的摘要。
#[derive(Debug, Clone)]
pub struct FlashReport {
    pub chip: String,
    pub flash_kb: u32,
    pub sectors_erased: usize,
    pub sectors_skipped: usize,
    pub bytes_written: usize,
    pub crc32_expected: u32,
    pub crc32_actual: u32,
    pub elapsed: Duration,
    pub reset_done: bool,
    pub verify_only: bool,
}

/// STM32F4 扇区描述。
#[derive(Debug, Clone, Copy)]
struct Sector {
    /// 写入 `FLASH_CR.SNB[4:0]` 的编码（Bank 2 为 16..27）。
    snb: u32,
    start: u32,
    size: u32,
}

struct ChipInfo {
    name: &'static str,
    flash_kb: u32,
    err_mask: u32,
    dual_bank: bool,
    sectors: Vec<Sector>,
}

const OPTCR_DB1M: u32 = 1 << 30;

fn build_f4_sectors(flash_kb: u32, dual_bank: bool) -> Vec<Sector> {
    let total_bytes = flash_kb * 1024;
    let bank_bytes = if dual_bank {
        total_bytes / 2
    } else {
        total_bytes
    };
    let mut out = Vec::new();
    let mut push_bank = |base: u32, limit: u32, snb_base: u32| {
        let layout: &[(u32, u32)] = &[
            (0x0000_0000, 0x4000),
            (0x0000_4000, 0x4000),
            (0x0000_8000, 0x4000),
            (0x0000_C000, 0x4000),
            (0x0001_0000, 0x1_0000),
            (0x0002_0000, 0x2_0000),
            (0x0004_0000, 0x2_0000),
            (0x0006_0000, 0x2_0000),
            (0x0008_0000, 0x2_0000),
            (0x000A_0000, 0x2_0000),
            (0x000C_0000, 0x2_0000),
            (0x000E_0000, 0x2_0000),
        ];
        for (idx, &(off, size)) in layout.iter().enumerate() {
            let start = base + off;
            if start >= limit {
                break;
            }
            out.push(Sector {
                snb: snb_base + idx as u32,
                start,
                size,
            });
        }
    };
    push_bank(FLASH_BASE_ADDR, FLASH_BASE_ADDR + bank_bytes, 0);
    if dual_bank {
        push_bank(
            FLASH_BASE_ADDR + bank_bytes,
            FLASH_BASE_ADDR + total_bytes,
            16,
        );
    }
    out
}

fn identify_stm32f4(probe: &mut Probe) -> Result<(ChipInfo, u32)> {
    let idcode = cortex::read_u32(probe, DBGMCU_IDCODE)?;
    let dev_id = idcode & 0x0FFF;
    let (name, err_mask) = match dev_id {
        0x413 => ("STM32F405/F407/F415/F417", SR_ERR_F407),
        0x419 => ("STM32F42x/F43x", SR_ERR_F42X),
        0x423 => ("STM32F401xB/C", SR_ERR_F407),
        0x433 => ("STM32F401xD/E", SR_ERR_F407),
        0x431 => ("STM32F411", SR_ERR_F407),
        _ => {
            return Err(Error::Target(trf!(
                "Unsupported MCU DEV_ID 0x{dev_id:03X} (DBGMCU_IDCODE 0x{idcode:08X}); built-in flasher currently supports STM32F4",
                "暂不支持的芯片 DEV_ID 0x{dev_id:03X}（DBGMCU_IDCODE 0x{idcode:08X}）；内置烧录器目前支持 STM32F4 系列"
            )))
        }
    };
    let raw_size = (cortex::read_u32(probe, STM32F4_FLASHSIZE_WORD)? >> 16) & 0xFFFF;
    let flash_kb = if (64..=2048).contains(&raw_size) {
        raw_size
    } else {
        1024
    };
    let optcr = cortex::read_u32(probe, FLASH_OPTCR)?;
    let dual_bank =
        dev_id == 0x419 && (flash_kb > 1024 || (flash_kb == 1024 && (optcr & OPTCR_DB1M) != 0));
    let sectors = build_f4_sectors(flash_kb, dual_bank);
    Ok((
        ChipInfo {
            name,
            flash_kb,
            err_mask,
            dual_bank,
            sectors,
        },
        optcr,
    ))
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        Err(Error::usage(tr("Flashing canceled", "烧录已取消")))
    } else {
        Ok(())
    }
}

fn wait_flash_idle(probe: &mut Probe, timeout: Duration, err_mask: u32) -> Result<()> {
    let deadline = Instant::now() + timeout;
    loop {
        let sr = cortex::read_u32(probe, FLASH_SR)?;
        if sr & SR_BSY == 0 {
            let errs = sr & err_mask;
            if errs != 0 {
                let _ = cortex::write_u32(probe, FLASH_SR, errs | SR_EOP);
                return Err(Error::Target(trf!(
                    "STM32 Flash error (FLASH_SR 0x{sr:08X})",
                    "STM32 Flash 操作报错（FLASH_SR 0x{sr:08X}）"
                )));
            }
            if sr & SR_EOP != 0 {
                cortex::write_u32(probe, FLASH_SR, SR_EOP)?;
            }
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout(trf!(
                "Timed out waiting for FLASH_SR.BSY to clear (0x{sr:08X})",
                "等待 FLASH_SR.BSY 清零超时（0x{sr:08X}）"
            )));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn reset_flash_caches(probe: &mut Probe, acr_disabled: u32) -> Result<()> {
    cortex::write_u32(probe, FLASH_ACR, acr_disabled | ACR_ICRST | ACR_DCRST)?;
    cortex::write_u32(probe, FLASH_ACR, acr_disabled)
}

fn unlock_flash(probe: &mut Probe) -> Result<()> {
    let cr = cortex::read_u32(probe, FLASH_CR)?;
    if cr & CR_LOCK != 0 {
        cortex::write_u32(probe, FLASH_KEYR, FLASH_KEY1)?;
        cortex::write_u32(probe, FLASH_KEYR, FLASH_KEY2)?;
    }
    let cr_after = cortex::read_u32(probe, FLASH_CR)?;
    if cr_after & CR_LOCK != 0 {
        return Err(Error::Target(trf!(
            "Failed to unlock FLASH_CR (0x{cr_after:08X})",
            "解锁 FLASH_CR 失败（0x{cr_after:08X}）"
        )));
    }
    Ok(())
}

fn lock_flash_best_effort(probe: &mut Probe) {
    let _ = cortex::write_u32(probe, FLASH_CR, CR_LOCK);
}

fn bytes_to_words_le(bytes: &[u8]) -> Vec<u32> {
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|c| u32::from_le_bytes(*c))
        .collect()
}

fn sector_overlap(sec: Sector, seg: &FlashSegment) -> Option<(u32, usize, usize)> {
    let sec_end = sec.start.checked_add(sec.size)?;
    let seg_end = seg.addr.checked_add(seg.data.len() as u32)?;
    let start = seg.addr.max(sec.start);
    let end = seg_end.min(sec_end);
    if start >= end {
        return None;
    }
    let word_start = ((start - seg.addr) / 4) as usize;
    let word_end = ((end - seg.addr) / 4) as usize;
    Some((start, word_start, word_end))
}

fn prepare_and_validate(probe: &mut Probe, image: &FlashImage) -> Result<ChipInfo> {
    let (chip, optcr) = identify_stm32f4(probe)?;
    // 检查 RDP 读保护（0xAA = Level 0 未保护）
    let rdp = (optcr >> 8) & 0xFF;
    if rdp != 0xAA {
        return Err(Error::Target(trf!(
            "Flash read protection (RDP=0x{rdp:02X}) is enabled; disable it before flashing",
            "芯片已开启读保护（RDP=0x{rdp:02X}），请先解除保护再烧录"
        )));
    }
    // 检查所有段都在片内 Flash 范围内
    let flash_end = FLASH_BASE_ADDR + chip.flash_kb * 1024;
    for seg in &image.segments {
        let seg_end = seg.addr.checked_add(seg.data.len() as u32).ok_or_else(|| {
            Error::usage(tr("Segment overflows 32-bit address space", "段地址溢出"))
        })?;
        if seg.addr < FLASH_BASE_ADDR || seg_end > flash_end {
            return Err(Error::usage(trf!(
                "Segment 0x{:08X}..0x{seg_end:08X} is outside {} Flash (0x{FLASH_BASE_ADDR:08X}..0x{flash_end:08X})",
                "段 0x{:08X}..0x{seg_end:08X} 超出 {} 的 Flash 范围（0x{FLASH_BASE_ADDR:08X}..0x{flash_end:08X}）",
                seg.addr,
                chip.name
            )));
        }
    }
    Ok(chip)
}

fn read_block_with_retry(
    probe: &mut Probe,
    addr: u32,
    count: usize,
    cancel: &AtomicBool,
) -> Result<Vec<u32>> {
    let mut last_err = None;
    for attempt in 0..MAX_BLOCK_RETRIES {
        check_cancel(cancel)?;
        match probe.read_block_words(addr, count, BLOCK_WORDS) {
            Ok(words) => return Ok(words),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 < MAX_BLOCK_RETRIES {
                    let _ = probe.clear_errors();
                    std::thread::sleep(Duration::from_millis(15 * (attempt as u64 + 1)));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Io(tr("Block read failed", "块读取失败").into())))
}

fn write_block_with_retry(
    probe: &mut Probe,
    addr: u32,
    words: &[u32],
    err_mask: u32,
    cancel: &AtomicBool,
) -> Result<()> {
    let mut cur = 0usize;
    let mut last_err = None;
    for attempt in 0..MAX_BLOCK_RETRIES {
        check_cancel(cancel)?;
        let cur_addr = addr + (cur * 4) as u32;
        match probe.write_block_words(cur_addr, &words[cur..], BLOCK_WORDS) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt + 1 >= MAX_BLOCK_RETRIES {
                    break;
                }
                let _ = probe.clear_errors();
                std::thread::sleep(Duration::from_millis(15 * (attempt as u64 + 1)));
                // 先回读当前块：已成功落盘的字不再重复编程（STM32F4 仅能把 1 写成 0）
                if let Ok(got) = read_block_with_retry(probe, cur_addr, words.len() - cur, cancel) {
                    if let Some(off) = words[cur..].iter().zip(&got).position(|(ew, gw)| ew != gw) {
                        let compatible = words[cur + off..]
                            .iter()
                            .zip(&got[off..])
                            .all(|(&ew, &gw)| (gw & ew) == ew);
                        if !compatible {
                            break;
                        }
                        cur += off;
                    } else {
                        // 数据已全部写入 Flash，只是无线/SWD ACK 丢失
                        return Ok(());
                    }
                }
                wait_flash_idle(probe, Duration::from_secs(2), err_mask)?;
                let _ = cortex::write_u32(probe, FLASH_CR, CR_PSIZE_X32 | CR_PG);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| Error::Io(tr("Block write failed", "块写入失败").into())))
}

fn sector_matches_flash(
    probe: &mut Probe,
    sec: Sector,
    image: &FlashImage,
    cancel: &AtomicBool,
) -> Result<bool> {
    for seg in &image.segments {
        let Some((addr, ws, we)) = sector_overlap(sec, seg) else {
            continue;
        };
        let words = bytes_to_words_le(&seg.data[ws * 4..we * 4]);
        let mut idx = 0usize;
        while idx < words.len() {
            check_cancel(cancel)?;
            let n = (words.len() - idx).min(BLOCK_WORDS);
            let got = read_block_with_retry(probe, addr + (idx * 4) as u32, n, cancel)?;
            if words[idx..idx + n] != got[..] {
                return Ok(false);
            }
            idx += n;
        }
    }
    Ok(true)
}

fn verify_image_words(
    probe: &mut Probe,
    image: &FlashImage,
    skipped_sectors: &[Sector],
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(FlashProgress),
    frac_start: f32,
    frac_span: f32,
) -> Result<u32> {
    let mut verified = 0usize;
    let mut mismatch_count = 0usize;
    let mut first_mismatch: Option<(u32, u32, u32)> = None;
    let mut actual_crc = Crc32::new();

    for seg in &image.segments {
        let expected = bytes_to_words_le(&seg.data);
        let mut idx = 0usize;
        while idx < expected.len() {
            check_cancel(cancel)?;
            let addr = seg.addr + (idx * 4) as u32;
            let skipped_hit = skipped_sectors
                .iter()
                .find(|s| addr >= s.start && addr < s.start + s.size);
            if let Some(sec) = skipped_hit {
                let words_left = ((sec.start + sec.size - addr) / 4) as usize;
                let n = (expected.len() - idx).min(words_left);
                for &ew in &expected[idx..idx + n] {
                    actual_crc.update(&ew.to_le_bytes());
                }
                idx += n;
                verified += n * 4;
            } else {
                let next_skip_start = skipped_sectors
                    .iter()
                    .map(|s| s.start)
                    .filter(|&start| start > addr)
                    .min()
                    .unwrap_or(u32::MAX);
                let max_words_before_skip = if next_skip_start == u32::MAX {
                    usize::MAX
                } else {
                    ((next_skip_start - addr) / 4) as usize
                };
                let n = (expected.len() - idx)
                    .min(BLOCK_WORDS)
                    .min(max_words_before_skip.max(1));
                let got = read_block_with_retry(probe, addr, n, cancel)?;
                for (j, (&ew, &gw)) in expected[idx..idx + n].iter().zip(&got).enumerate() {
                    actual_crc.update(&gw.to_le_bytes());
                    if ew != gw {
                        mismatch_count += 1;
                        if first_mismatch.is_none() {
                            first_mismatch = Some((addr + (j * 4) as u32, ew, gw));
                        }
                    }
                }
                idx += n;
                verified += n * 4;
            }
            let frac = frac_start + frac_span * (verified as f32 / image.total_bytes.max(1) as f32);
            on_progress(FlashProgress {
                phase: FlashPhase::Verify,
                fraction: frac,
                message: trf!(
                    "Verifying {} / {} bytes...",
                    "正在校验 {} / {} 字节……",
                    verified,
                    image.total_bytes
                ),
            });
        }
    }

    let got_crc = actual_crc.finish();
    if let Some((bad_addr, ew, gw)) = first_mismatch {
        return Err(Error::Target(trf!(
            "Verification FAILED: {mismatch_count} word(s) mismatched (first at 0x{bad_addr:08X}: expected 0x{ew:08X}, got 0x{gw:08X}; CRC32 expected 0x{:08X}, got 0x{got_crc:08X})",
            "校验失败：共 {mismatch_count} 个字不一致（首个在 0x{bad_addr:08X}：期望 0x{ew:08X}，读回 0x{gw:08X}；CRC32 期望 0x{:08X}，读回 0x{got_crc:08X}）",
            image.crc32
        )));
    }
    if got_crc != image.crc32 {
        return Err(Error::Target(trf!(
            "Verification FAILED: CRC32 mismatch (expected 0x{:08X}, got 0x{got_crc:08X})",
            "校验失败：CRC32 不一致（期望 0x{:08X}，读回 0x{got_crc:08X}）",
            image.crc32
        )));
    }
    Ok(got_crc)
}

/// 标准 IEEE 802.3 CRC-32。
#[derive(Debug, Clone)]
pub struct Crc32 {
    state: u32,
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc32 {
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.state ^= u32::from(b);
            for _ in 0..8 {
                let mask = (self.state & 1).wrapping_neg();
                self.state = (self.state >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
    }

    pub fn finish(self) -> u32 {
        !self.state
    }
}

/// 计算一段字节的 CRC-32。
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut c = Crc32::new();
    c.update(bytes);
    c.finish()
}

/// 仅回读校验 STM32F4 Flash 与镜像是否一致（不解锁、不擦除、不写入）。
/// 若调用前内核处于运行状态，校验结束后自动恢复运行。
pub fn verify_stm32f4(
    probe: &mut Probe,
    image: &FlashImage,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(FlashProgress),
) -> Result<FlashReport> {
    let started = Instant::now();
    on_progress(FlashProgress {
        phase: FlashPhase::Identify,
        fraction: 0.0,
        message: tr(
            "Identifying MCU for read-only verify...",
            "正在识别芯片以执行仅校验……",
        )
        .into(),
    });
    let was_halted = cortex::status(probe).is_ok_and(|s| s.state == cortex::CoreState::Halted);
    if !was_halted {
        cortex::halt(probe)?;
    }
    let res = (|| -> Result<(ChipInfo, u32)> {
        let chip = prepare_and_validate(probe, image)?;
        let orig_acr = cortex::read_u32(probe, FLASH_ACR)?;
        let acr_off = orig_acr & !(ACR_ICEN | ACR_DCEN);
        cortex::write_u32(probe, FLASH_ACR, acr_off)?;
        let body = (|| -> Result<u32> {
            reset_flash_caches(probe, acr_off)?;
            verify_image_words(probe, image, &[], cancel, &mut on_progress, 0.05, 0.94)
        })();
        let _ = reset_flash_caches(probe, acr_off);
        let _ = cortex::write_u32(probe, FLASH_ACR, orig_acr);
        let crc = body?;
        Ok((chip, crc))
    })();
    if !was_halted {
        let _ = cortex::resume(probe);
    }
    let (chip, crc32_actual) = res?;
    Ok(FlashReport {
        chip: chip.name.into(),
        flash_kb: chip.flash_kb,
        sectors_erased: 0,
        sectors_skipped: 0,
        bytes_written: 0,
        crc32_expected: image.crc32,
        crc32_actual,
        elapsed: started.elapsed(),
        reset_done: false,
        verify_only: true,
    })
}

/// 执行完整的 STM32F4 烧录流程：**识别 -> （可选智能扇区比对跳过）-> 擦除 -> 写入 -> 回读校验（含 CRC-32）-> 可选复位运行**。
///
/// 校验失败时**不会**执行复位，并在错误消息中给出首个不一致地址、期望值、读回值与 CRC-32。
pub fn flash_stm32f4(
    probe: &mut Probe,
    image: &FlashImage,
    opts: FlashOptions,
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(FlashProgress),
) -> Result<FlashReport> {
    let started = Instant::now();
    on_progress(FlashProgress {
        phase: FlashPhase::Identify,
        fraction: 0.0,
        message: tr(
            "Halting core and identifying MCU...",
            "正在停住内核并识别芯片……",
        )
        .into(),
    });
    cortex::halt(probe)?;
    let chip = prepare_and_validate(probe, image)?;

    // 确定镜像涉及的扇区
    let touched_sectors: Vec<Sector> = if opts.chip_erase {
        chip.sectors.clone()
    } else {
        chip.sectors
            .iter()
            .copied()
            .filter(|sec| {
                image
                    .segments
                    .iter()
                    .any(|seg| sector_overlap(*sec, seg).is_some())
            })
            .collect()
    };

    // 保存并关闭 ART 缓存，避免读写到陈旧缓存行
    let orig_acr = cortex::read_u32(probe, FLASH_ACR)?;
    let acr_off = orig_acr & !(ACR_ICEN | ACR_DCEN);
    cortex::write_u32(probe, FLASH_ACR, acr_off)?;

    let body = (|| -> Result<(usize, usize, usize, u32)> {
        reset_flash_caches(probe, acr_off)?;
        // 智能跳过未变化扇区：先按块比对，遇到首个不一致字立即退出该扇区检查
        let mut sectors_to_erase: Vec<Sector> = Vec::new();
        let mut skipped_sectors: Vec<Sector> = Vec::new();
        if !opts.chip_erase && opts.smart_skip {
            let total_touched = touched_sectors.len().max(1);
            for (i, &sec) in touched_sectors.iter().enumerate() {
                check_cancel(cancel)?;
                on_progress(FlashProgress {
                    phase: FlashPhase::Erase,
                    fraction: 0.02 + 0.06 * (i as f32 / total_touched as f32),
                    message: trf!(
                        "Checking sector {} ({}/{})...",
                        "正在比对扇区 {}（{}/{}）……",
                        sec.snb,
                        i + 1,
                        touched_sectors.len()
                    ),
                });
                if sector_matches_flash(probe, sec, image, cancel)? {
                    skipped_sectors.push(sec);
                } else {
                    sectors_to_erase.push(sec);
                }
            }
        } else {
            sectors_to_erase = touched_sectors.clone();
        }

        let erase_count = sectors_to_erase.len();
        let skip_count = skipped_sectors.len();
        let mut bytes_written = 0usize;

        if opts.chip_erase || erase_count > 0 {
            wait_flash_idle(probe, Duration::from_secs(2), chip.err_mask)?;
            cortex::write_u32(probe, FLASH_SR, chip.err_mask | SR_EOP)?;
            unlock_flash(probe)?;

            // 擦除阶段
            if opts.chip_erase {
                check_cancel(cancel)?;
                on_progress(FlashProgress {
                    phase: FlashPhase::Erase,
                    fraction: 0.08,
                    message: trf!("Mass-erasing {}...", "正在全片擦除 {}……", chip.name),
                });
                let mer = if chip.dual_bank {
                    CR_MER | CR_MER1
                } else {
                    CR_MER
                };
                cortex::write_u32(probe, FLASH_CR, CR_PSIZE_X32 | mer)?;
                cortex::write_u32(probe, FLASH_CR, CR_PSIZE_X32 | mer | CR_STRT)?;
                wait_flash_idle(probe, Duration::from_secs(40), chip.err_mask)?;
                cortex::write_u32(probe, FLASH_CR, 0)?;
            } else {
                for (i, sec) in sectors_to_erase.iter().enumerate() {
                    check_cancel(cancel)?;
                    let frac = 0.08 + 0.22 * (i as f32 / erase_count.max(1) as f32);
                    on_progress(FlashProgress {
                        phase: FlashPhase::Erase,
                        fraction: frac,
                        message: trf!(
                            "Erasing sector {} ({}/{}) at 0x{:08X} ({} KiB)...",
                            "正在擦除扇区 {}（{}/{}），0x{:08X}（{} KiB）……",
                            sec.snb,
                            i + 1,
                            erase_count,
                            sec.start,
                            sec.size / 1024
                        ),
                    });
                    let cr = CR_PSIZE_X32 | CR_SER | (sec.snb << CR_SNB_SHIFT);
                    cortex::write_u32(probe, FLASH_CR, cr)?;
                    cortex::write_u32(probe, FLASH_CR, cr | CR_STRT)?;
                    wait_flash_idle(probe, Duration::from_secs(12), chip.err_mask)?;
                }
                cortex::write_u32(probe, FLASH_CR, 0)?;
            }

            // 计算本次需要写入的总字节数（用于进度条）
            let total_to_write: usize = if opts.chip_erase {
                image.total_bytes
            } else {
                sectors_to_erase
                    .iter()
                    .flat_map(|sec| {
                        image
                            .segments
                            .iter()
                            .filter_map(move |seg| sector_overlap(*sec, seg))
                    })
                    .map(|(_, ws, we)| (we - ws) * 4)
                    .sum()
            };

            // 写入阶段：提高 WAIT 重试容限，直接经 DAP_TransferBlock 连续写入并带单块重试
            probe.transfer_configure(0, FLASH_WAIT_RETRY, 0)?;
            let prog_res = (|| -> Result<()> {
                cortex::write_u32(probe, FLASH_CR, CR_PSIZE_X32 | CR_PG)?;
                let mut chunks_since_check = 0usize;
                let mut write_range = |addr_base: u32, words: &[u32]| -> Result<()> {
                    let mut idx = 0usize;
                    while idx < words.len() {
                        check_cancel(cancel)?;
                        let addr = addr_base + (idx * 4) as u32;
                        let n = (words.len() - idx).min(BLOCK_WORDS);
                        write_block_with_retry(
                            probe,
                            addr,
                            &words[idx..idx + n],
                            chip.err_mask,
                            cancel,
                        )?;
                        idx += n;
                        bytes_written += n * 4;
                        chunks_since_check += 1;
                        if chunks_since_check >= 8 {
                            wait_flash_idle(probe, Duration::from_secs(2), chip.err_mask)?;
                            chunks_since_check = 0;
                        }
                        let frac =
                            0.30 + 0.40 * (bytes_written as f32 / total_to_write.max(1) as f32);
                        on_progress(FlashProgress {
                            phase: FlashPhase::Program,
                            fraction: frac,
                            message: trf!(
                                "Programming {} / {} bytes...",
                                "正在写入 {} / {} 字节……",
                                bytes_written,
                                total_to_write
                            ),
                        });
                    }
                    Ok(())
                };
                if opts.chip_erase {
                    for seg in &image.segments {
                        let words = bytes_to_words_le(&seg.data);
                        write_range(seg.addr, &words)?;
                    }
                } else {
                    for &sec in &sectors_to_erase {
                        for seg in &image.segments {
                            if let Some((addr, ws, we)) = sector_overlap(sec, seg) {
                                let words = bytes_to_words_le(&seg.data[ws * 4..we * 4]);
                                write_range(addr, &words)?;
                            }
                        }
                    }
                }
                wait_flash_idle(probe, Duration::from_secs(2), chip.err_mask)?;
                Ok(())
            })();
            if prog_res.is_err() {
                // 先清 DP 粘滞错误，再清 FLASH_CR.PG 并恢复重试阈值与锁位
                let _ = probe.clear_errors();
            }
            let _ = cortex::write_u32(probe, FLASH_CR, 0);
            let _ = probe.transfer_configure(0, DEFAULT_WAIT_RETRY, 0);
            lock_flash_best_effort(probe);
            prog_res?;

            // 清空 ART 缓存后再回读校验
            reset_flash_caches(probe, acr_off)?;
        }

        // 校验阶段：对变更扇区逐字回读，对已确认一致的跳过扇区直接累计 CRC-32
        let got_crc = verify_image_words(
            probe,
            image,
            &skipped_sectors,
            cancel,
            &mut on_progress,
            0.70,
            0.28,
        )?;
        Ok((erase_count, skip_count, bytes_written, got_crc))
    })();

    // 确保无论成败都锁回 Flash 并恢复缓存配置
    lock_flash_best_effort(probe);
    let _ = reset_flash_caches(probe, acr_off);
    let _ = cortex::write_u32(probe, FLASH_ACR, orig_acr);
    let (sectors_erased, sectors_skipped, bytes_written, crc32_actual) = body?;

    let mut reset_done = false;
    if opts.reset_after {
        on_progress(FlashProgress {
            phase: FlashPhase::Reset,
            fraction: 0.99,
            message: tr("Verified! Resetting target...", "校验通过！正在复位运行……").into(),
        });
        cortex::reset(probe, AfterReset::Run)?;
        reset_done = true;
    }

    Ok(FlashReport {
        chip: chip.name.into(),
        flash_kb: chip.flash_kb,
        sectors_erased,
        sectors_skipped,
        bytes_written,
        crc32_expected: image.crc32,
        crc32_actual,
        elapsed: started.elapsed(),
        reset_done,
        verify_only: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raw::transport::Transport;
    use std::sync::{Arc, Mutex};

    struct FakeF4 {
        idcode: u32,
        flash_kb: u32,
        optcr: u32,
        acr: u32,
        cr: u32,
        sr: u32,
        key_step: u8,
        tar: u32,
        flash: Vec<u8>,
        corrupt_once: Option<(u32, u32)>,
        resets: usize,
        saw_1k_wrap: bool,
        demcr: u32,
        dhcsr: u32,
        erase_ops: usize,
        keyr_writes: usize,
        cr_writes: usize,
        fail_write_after: Option<usize>,
        double_prog_bad: bool,
        events: Vec<&'static str>,
    }

    impl FakeF4 {
        fn new(flash_kb: u32) -> Self {
            Self {
                idcode: 0x1007_6413, // STM32F407
                flash_kb,
                optcr: 0x0FFF_AAED, // RDP = 0xAA
                acr: 0x0000_0705,
                cr: CR_LOCK,
                sr: 0,
                key_step: 0,
                tar: 0,
                flash: vec![0xFF; (flash_kb as usize) * 1024],
                corrupt_once: None,
                resets: 0,
                saw_1k_wrap: false,
                demcr: 0,
                dhcsr: 0x0001_0000,
                erase_ops: 0,
                keyr_writes: 0,
                cr_writes: 0,
                fail_write_after: None,
                double_prog_bad: false,
                events: Vec::new(),
            }
        }

        fn read_word(&mut self, addr: u32) -> u32 {
            match addr {
                DBGMCU_IDCODE => self.idcode,
                STM32F4_FLASHSIZE_WORD => self.flash_kb << 16,
                FLASH_ACR => self.acr,
                FLASH_SR => self.sr,
                FLASH_CR => self.cr,
                FLASH_OPTCR => self.optcr,
                cortex::DEMCR => self.demcr,
                cortex::DHCSR => {
                    let v = self.dhcsr;
                    self.dhcsr &= !(1 << 25);
                    v
                }
                a if a >= FLASH_BASE_ADDR && a + 4 <= FLASH_BASE_ADDR + self.flash.len() as u32 => {
                    let off = (a - FLASH_BASE_ADDR) as usize;
                    let mut v = u32::from_le_bytes([
                        self.flash[off],
                        self.flash[off + 1],
                        self.flash[off + 2],
                        self.flash[off + 3],
                    ]);
                    if let Some((ca, mask)) = self.corrupt_once {
                        if a == ca {
                            v ^= mask;
                        }
                    }
                    v
                }
                _ => 0,
            }
        }

        fn write_word(&mut self, addr: u32, val: u32) {
            match addr {
                FLASH_ACR => self.acr = val & !(ACR_ICRST | ACR_DCRST),
                FLASH_KEYR => {
                    self.keyr_writes += 1;
                    if self.key_step == 0 && val == FLASH_KEY1 {
                        self.key_step = 1;
                    } else if self.key_step == 1 && val == FLASH_KEY2 {
                        self.key_step = 0;
                        self.cr &= !CR_LOCK;
                    } else {
                        self.key_step = 0;
                    }
                }
                FLASH_SR => self.sr &= !val,
                FLASH_CR => {
                    self.cr_writes += 1;
                    if val == 0 {
                        self.events.push("cr_zero");
                    }
                    if val & CR_LOCK != 0 {
                        self.cr = CR_LOCK;
                        return;
                    }
                    self.cr = val & !CR_STRT;
                    if val & CR_STRT != 0 {
                        if val & CR_MER != 0 {
                            self.erase_ops += 1;
                            self.flash.fill(0xFF);
                            self.sr |= SR_EOP;
                        } else if val & CR_SER != 0 {
                            self.erase_ops += 1;
                            let snb = (val >> CR_SNB_SHIFT) & 0x1F;
                            let dual = (self.idcode & 0x0FFF) == 0x419
                                && (self.flash_kb > 1024
                                    || (self.flash_kb == 1024 && (self.optcr & OPTCR_DB1M) != 0));
                            let sectors = build_f4_sectors(self.flash_kb, dual);
                            if let Some(sec) = sectors.into_iter().find(|s| s.snb == snb) {
                                let off = (sec.start - FLASH_BASE_ADDR) as usize;
                                self.flash[off..off + sec.size as usize].fill(0xFF);
                            }
                            self.sr |= SR_EOP;
                        }
                    }
                }
                cortex::DEMCR => self.demcr = val,
                cortex::DHCSR => {
                    if val & (1 << 1) != 0 {
                        self.dhcsr = 0x0003_0003;
                    } else {
                        self.dhcsr = 0x0001_0001;
                    }
                }
                cortex::AIRCR => {
                    if val == 0x05FA_0004 {
                        self.resets += 1;
                        self.dhcsr |= 1 << 25;
                    }
                }
                a if a >= FLASH_BASE_ADDR
                    && a + 4 <= FLASH_BASE_ADDR + self.flash.len() as u32
                    && self.cr & CR_PG != 0
                    && self.cr & CR_LOCK == 0 =>
                {
                    let off = (a - FLASH_BASE_ADDR) as usize;
                    let old = u32::from_le_bytes([
                        self.flash[off],
                        self.flash[off + 1],
                        self.flash[off + 2],
                        self.flash[off + 3],
                    ]);
                    // 真实 Flash 只能把 1 写成 0；若重复写非 0xFFFF_FFFF 字且值变化则记为异常
                    if old != 0xFFFF_FFFF {
                        self.double_prog_bad = true;
                    }
                    let next = old & val;
                    self.flash[off..off + 4].copy_from_slice(&next.to_le_bytes());
                }
                _ => {}
            }
        }
    }

    #[derive(Clone)]
    struct FakeTransport {
        mcu: Arc<Mutex<FakeF4>>,
        last: Arc<Mutex<Vec<u8>>>,
    }

    impl Transport for FakeTransport {
        fn describe(&self) -> String {
            "FakeF4".into()
        }

        fn send(&mut self, data: &[u8]) -> Result<()> {
            let mut m = self.mcu.lock().unwrap();
            let resp = match data[0] {
                0x00 if data[1] == 0xFF => vec![0x00, 2, 0x00, 0x04], // 1024 B packet
                0x04 | 0x08 => {
                    if data[0] == 0x08 {
                        m.events.push("clear_errors");
                    }
                    vec![data[0], 0x00]
                }
                0x05 => {
                    let req = data[3];
                    match req {
                        0x08 => vec![0x05, 1, 1], // DP SELECT
                        0x03 => {
                            let mut r = vec![0x05, 1, 1];
                            r.extend_from_slice(&0x2300_0002u32.to_le_bytes());
                            r
                        }
                        0x01 => vec![0x05, 1, 1], // CSW
                        0x05 => {
                            m.tar = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
                            vec![0x05, 1, 1]
                        }
                        _ => vec![0x05, 0, 7],
                    }
                }
                0x06 => {
                    let count = u16::from_le_bytes([data[2], data[3]]) as usize;
                    let req = data[4];
                    let start_page = m.tar & !0x3FF;
                    let end_addr = m.tar + (count.saturating_sub(1) * 4) as u32;
                    if (end_addr & !0x3FF) != start_page {
                        m.saw_1k_wrap = true;
                    }
                    if req == 0x0D {
                        let fail_at = m.fail_write_after.take();
                        let limit = fail_at.map_or(count, |k| k.min(count));
                        for i in 0..limit {
                            let o = 5 + i * 4;
                            let w = u32::from_le_bytes([
                                data[o],
                                data[o + 1],
                                data[o + 2],
                                data[o + 3],
                            ]);
                            let a = m.tar;
                            m.write_word(a, w);
                            m.tar = a + 4;
                        }
                        if fail_at.is_some() {
                            m.events.push("block_write_fail");
                            vec![0x06, limit as u8, 0, 0x02] // WAIT/FAULT style error
                        } else {
                            m.events.push("block_write_ok");
                            vec![0x06, data[2], data[3], 1]
                        }
                    } else {
                        let mut r = vec![0x06, data[2], data[3], 1];
                        for _ in 0..count {
                            let a = m.tar;
                            let w = m.read_word(a);
                            r.extend_from_slice(&w.to_le_bytes());
                            m.tar = a + 4;
                        }
                        r
                    }
                }
                0x81 => {
                    let addr = u32::from_le_bytes([data[6], data[7], data[8], data[9]]);
                    if !addr.is_multiple_of(4) {
                        vec![0x81, 0, 1, data[3], data[4], 0x2F]
                    } else {
                        let v = m.read_word(addr);
                        let mut r = vec![0x81, 0, 1, data[3], data[4], 0];
                        r.extend_from_slice(&v.to_le_bytes());
                        r
                    }
                }
                0x82 => {
                    let addr = u32::from_le_bytes([data[6], data[7], data[8], data[9]]);
                    if !addr.is_multiple_of(4) {
                        vec![0x82, 0, 1, data[3], data[4], 0x2F]
                    } else {
                        let v = u32::from_le_bytes([data[13], data[14], data[15], data[16]]);
                        m.write_word(addr, v);
                        vec![0x82, 0, 1, data[3], data[4], 0]
                    }
                }
                _ => vec![0xFF],
            };
            *self.last.lock().unwrap() = resp;
            Ok(())
        }

        fn recv(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
            Ok(std::mem::take(&mut *self.last.lock().unwrap()))
        }
    }

    fn make_probe(mcu: Arc<Mutex<FakeF4>>) -> Probe {
        let t = FakeTransport {
            mcu,
            last: Arc::new(Mutex::new(Vec::new())),
        };
        let mut p = Probe::new(Box::new(t), Duration::from_secs(2));
        p.query_packet_size().unwrap();
        p
    }

    #[test]
    fn flash_and_verify_across_1k_boundary() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        let mut probe = make_probe(mcu.clone());
        let mut payload = vec![0u8; 3000];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 37) ^ 0xA5) as u8;
        }
        // 从非 1K 对齐地址 0x0800_0300 开始，跨多个 1 KiB 边界和第 0 扇区
        let img = FlashImage::from_segments(vec![(0x0800_0300, payload)]).unwrap();
        let cancel = AtomicBool::new(false);
        let report =
            flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).unwrap();
        assert_eq!(report.bytes_written, 3000);
        assert_eq!(report.crc32_expected, report.crc32_actual);
        assert_eq!(report.sectors_erased, 1);
        assert!(report.reset_done);
        let m = mcu.lock().unwrap();
        assert!(!m.saw_1k_wrap, "crossed ADIv5 1 KiB TAR boundary");
        assert_eq!(m.resets, 1);
        assert_eq!(m.cr & CR_LOCK, CR_LOCK);
    }

    #[test]
    fn verify_detects_corruption_and_skips_reset() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        mcu.lock().unwrap().corrupt_once = Some((0x0800_0104, 0x0000_0008));
        let mut probe = make_probe(mcu.clone());
        let img = FlashImage::from_segments(vec![(0x0800_0000, vec![0x12; 1024])]).unwrap();
        let cancel = AtomicBool::new(false);
        let err = flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("0x08000104"), "{err}");
        let m = mcu.lock().unwrap();
        assert_eq!(m.resets, 0, "must not reset when verification fails");
        assert_eq!(m.cr & CR_LOCK, CR_LOCK);
    }

    #[test]
    fn rejects_rdp_and_unknown_mcu_before_erasing() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        mcu.lock().unwrap().optcr = 0x0FFF_00ED; // RDP enabled
        let mut probe = make_probe(mcu.clone());
        let img = FlashImage::from_segments(vec![(0x0800_0000, vec![0x34; 16])]).unwrap();
        let cancel = AtomicBool::new(false);
        assert!(flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).is_err());
        assert_eq!(mcu.lock().unwrap().cr & CR_LOCK, CR_LOCK);

        mcu.lock().unwrap().optcr = 0x0FFF_AAED;
        mcu.lock().unwrap().idcode = 0x1000_6450; // unknown DEV_ID
        assert!(flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).is_err());
    }

    #[test]
    fn merges_segments_with_small_gaps_and_aligns() {
        let img = FlashImage::from_segments(vec![
            (0x0800_0000, vec![1, 2, 3]),
            (0x0800_0008, vec![4, 5, 6, 7]),
            (0x0802_0000, vec![9, 10]),
        ])
        .unwrap();
        assert_eq!(img.segments.len(), 2);
        assert_eq!(
            img.segments[0].data,
            vec![1, 2, 3, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 4, 5, 6, 7]
        );
        assert_eq!(img.segments[1].data, vec![9, 10, 0xFF, 0xFF]);
        assert_eq!(
            img.crc32,
            crc32(
                &[
                    img.segments[0].data.as_slice(),
                    img.segments[1].data.as_slice()
                ]
                .concat()
            )
        );
    }

    #[test]
    fn dual_bank_1mb_and_2mb_sector_maps() {
        let s1 = build_f4_sectors(1024, true);
        assert_eq!(s1.len(), 16);
        assert_eq!((s1[7].snb, s1[7].start), (7, 0x0806_0000));
        assert_eq!((s1[8].snb, s1[8].start), (16, 0x0808_0000));
        assert_eq!((s1[15].snb, s1[15].start), (23, 0x080E_0000));

        let s2 = build_f4_sectors(2048, true);
        assert_eq!(s2.len(), 24);
        assert_eq!((s2[11].snb, s2[11].start), (11, 0x080E_0000));
        assert_eq!((s2[12].snb, s2[12].start), (16, 0x0810_0000));
        assert_eq!((s2[23].snb, s2[23].start), (27, 0x081E_0000));
    }

    #[test]
    fn smart_skip_avoids_erasing_unchanged_sector() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        let mut probe = make_probe(mcu.clone());
        let cancel = AtomicBool::new(false);
        let seg0 = vec![0x11u8; 512];
        let seg1 = vec![0x22u8; 512];
        let img = FlashImage::from_segments(vec![(0x0800_0000, seg0.clone()), (0x0800_4000, seg1)])
            .unwrap();

        let r1 = flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).unwrap();
        assert_eq!(r1.sectors_erased, 2);
        assert_eq!(r1.sectors_skipped, 0);
        assert_eq!(r1.bytes_written, 1024);

        // Identical image: 0 erases, 0 writes, 2 skipped, no KEYR unlock
        let keyr_before = mcu.lock().unwrap().keyr_writes;
        let r2 = flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).unwrap();
        assert_eq!(r2.sectors_erased, 0);
        assert_eq!(r2.sectors_skipped, 2);
        assert_eq!(r2.bytes_written, 0);
        assert_eq!(r2.crc32_actual, img.crc32);
        assert_eq!(mcu.lock().unwrap().keyr_writes, keyr_before);

        // Change only sector 1: only 1 sector erased and rewritten
        let mut seg1_mod = vec![0x22u8; 512];
        seg1_mod[16] = 0x99;
        let img2 =
            FlashImage::from_segments(vec![(0x0800_0000, seg0), (0x0800_4000, seg1_mod)]).unwrap();
        let r3 =
            flash_stm32f4(&mut probe, &img2, FlashOptions::default(), &cancel, |_| {}).unwrap();
        assert_eq!(r3.sectors_erased, 1);
        assert_eq!(r3.sectors_skipped, 1);
        assert_eq!(r3.bytes_written, 512);
        assert_eq!(r3.crc32_actual, img2.crc32);
    }

    #[test]
    fn verify_only_passes_and_detects_mismatch() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        let mut probe = make_probe(mcu.clone());
        let cancel = AtomicBool::new(false);
        let img = FlashImage::from_segments(vec![(0x0800_0000, vec![0x5Au8; 512])]).unwrap();
        flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).unwrap();

        {
            let mut m = mcu.lock().unwrap();
            m.erase_ops = 0;
            m.keyr_writes = 0;
            m.cr_writes = 0;
            m.dhcsr = 0x0001_0000; // Running before verify
        }
        let vr = verify_stm32f4(&mut probe, &img, &cancel, |_| {}).unwrap();
        assert!(vr.verify_only);
        assert_eq!(vr.sectors_erased, 0);
        assert_eq!(vr.bytes_written, 0);
        assert_eq!(vr.crc32_actual, img.crc32);
        {
            let m = mcu.lock().unwrap();
            assert_eq!(m.erase_ops, 0);
            assert_eq!(m.keyr_writes, 0);
            assert_eq!(m.cr_writes, 0);
            assert_eq!(m.dhcsr & (1 << 17), 0, "should resume running target");
        }

        // Mismatch reported without modifying Flash
        mcu.lock().unwrap().flash[12] ^= 0x04;
        let err = verify_stm32f4(&mut probe, &img, &cancel, |_| {})
            .unwrap_err()
            .to_string();
        assert!(err.contains("0x0800000C"), "{err}");
        assert_eq!(mcu.lock().unwrap().erase_ops, 0);
    }

    #[test]
    fn retries_transient_block_write_error_and_clears_sticky_dp() {
        let mcu = Arc::new(Mutex::new(FakeF4::new(1024)));
        mcu.lock().unwrap().fail_write_after = Some(3);
        let mut probe = make_probe(mcu.clone());
        let cancel = AtomicBool::new(false);
        let payload: Vec<u8> = (0..128).map(|i| (i * 13) as u8).collect();
        let img = FlashImage::from_segments(vec![(0x0800_0000, payload)]).unwrap();
        let report =
            flash_stm32f4(&mut probe, &img, FlashOptions::default(), &cancel, |_| {}).unwrap();
        assert_eq!(report.crc32_actual, img.crc32);
        let m = mcu.lock().unwrap();
        assert!(
            !m.double_prog_bad,
            "must not re-program already written words"
        );
        let fail_pos = m
            .events
            .iter()
            .position(|&e| e == "block_write_fail")
            .unwrap();
        let clr_pos = m.events[fail_pos + 1..]
            .iter()
            .position(|&e| e == "clear_errors")
            .unwrap()
            + fail_pos
            + 1;
        let ok_pos = m.events[clr_pos + 1..]
            .iter()
            .position(|&e| e == "block_write_ok")
            .unwrap()
            + clr_pos
            + 1;
        assert!(
            fail_pos < clr_pos && clr_pos < ok_pos,
            "events={:?}",
            m.events
        );
    }
}
