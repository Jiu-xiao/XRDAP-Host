//! 左栏卡片：STM32F4 无线/有线烧录与回读校验（CRC-32）。

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use eframe::egui::{self, RichText};
use xrdap::flash::FlashOptions;
use xrdap::lang::tr;
use xrdap::trf;

use crate::gui::app::App;
use crate::gui::theme;
use crate::gui::widgets::{fill_width, right_to_left_row};
use crate::gui::worker::Cmd;

fn parse_u32_addr(text: &str) -> Result<u32, String> {
    let t = text.trim();
    let v = if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u32::from_str_radix(hex, 16)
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

impl App {
    fn resolve_flash_image(&mut self) -> Option<(PathBuf, u32)> {
        let raw_path = if self.flash_follow_elf {
            self.elf_path.trim().to_string()
        } else {
            self.flash_path.trim().to_string()
        };
        if raw_path.is_empty() {
            self.log(
                tr(
                    "Choose a firmware file (.elf or .bin) first",
                    "请先选择固件文件（.elf 或 .bin）",
                )
                .into(),
            );
            return None;
        }
        let path = PathBuf::from(&raw_path);
        let is_bin = path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
        let bin_base = if is_bin {
            match parse_u32_addr(&self.flash_bin_base) {
                Ok(a) => a,
                Err(e) => {
                    self.log(e);
                    return None;
                }
            }
        } else {
            xrdap::flash::FLASH_BASE_ADDR
        };
        if self.sampling || self.starting {
            self.log(tr("Stop sampling before flashing", "烧录/校验前请先停止采样").into());
            return None;
        }
        Some((path, bin_base))
    }

    pub(crate) fn start_flash(&mut self) {
        let Some((path, bin_base)) = self.resolve_flash_image() else {
            return;
        };
        self.flash_cancel.store(false, Ordering::Relaxed);
        self.flash_busy = true;
        self.flash_progress = None;
        self.flash_result = None;
        let opts = FlashOptions {
            chip_erase: self.flash_chip_erase,
            reset_after: self.flash_reset_after,
            smart_skip: self.flash_smart_skip,
        };
        self.log(trf!(
            "Flashing {} (with read-back verify)...",
            "开始烧录并校验 {}……",
            path.display()
        ));
        self.send(Cmd::Flash {
            path,
            bin_base,
            opts,
            cancel: self.flash_cancel.clone(),
        });
    }

    pub(crate) fn start_verify(&mut self) {
        let Some((path, bin_base)) = self.resolve_flash_image() else {
            return;
        };
        self.flash_cancel.store(false, Ordering::Relaxed);
        self.flash_busy = true;
        self.flash_progress = None;
        self.flash_result = None;
        self.log(trf!(
            "Verifying {} (read-only)...",
            "开始回读校验 {}……",
            path.display()
        ));
        self.send(Cmd::Verify {
            path,
            bin_base,
            cancel: self.flash_cancel.clone(),
        });
    }

    pub(crate) fn ui_flash(&mut self, ui: &mut egui::Ui) {
        theme::section(ui, "XRDAP / FLASH", tr("Flash & Verify", "烧录与校验"));
        let idle = !self.flash_busy;
        ui.add_enabled_ui(idle, |ui| {
            ui.checkbox(
                &mut self.flash_follow_elf,
                tr("Use loaded ELF above", "跟随上方 ELF 文件"),
            );
            if !self.flash_follow_elf {
                right_to_left_row(ui, |ui| {
                    if ui
                        .button("…")
                        .on_hover_text(tr("Choose .elf or .bin", "选择 .elf 或 .bin"))
                        .clicked()
                    {
                        let mut d = rfd::FileDialog::new()
                            .add_filter("Firmware", &["elf", "axf", "out", "bin"])
                            .add_filter(tr("All files", "所有文件"), &["*"]);
                        let cur = self.flash_path.trim();
                        let hint = if cur.is_empty() {
                            self.elf_path.trim()
                        } else {
                            cur
                        };
                        if let Some(dir) = Path::new(hint).parent().filter(|p| p.is_dir()) {
                            d = d.set_directory(dir);
                        }
                        if let Some(p) = d.pick_file() {
                            self.flash_path = p.display().to_string();
                        }
                    }
                    ui.add(
                        egui::TextEdit::singleline(&mut self.flash_path)
                            .hint_text(tr("Firmware (.elf / .bin)", "固件文件（.elf / .bin）"))
                            .desired_width(fill_width(ui)),
                    );
                });
            }
            let active_path = if self.flash_follow_elf {
                self.elf_path.trim()
            } else {
                self.flash_path.trim()
            };
            let is_bin = Path::new(active_path)
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("bin"));
            if is_bin {
                ui.horizontal(|ui| {
                    ui.label(tr("Base address", "起始地址"));
                    ui.add(
                        egui::TextEdit::singleline(&mut self.flash_bin_base).desired_width(110.0),
                    );
                });
            }
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(
                    &mut self.flash_reset_after,
                    tr("Reset & run after verify", "校验通过后复位运行"),
                );
                ui.checkbox(&mut self.flash_chip_erase, tr("Chip erase", "全片擦除"))
                    .on_hover_text(tr(
                        "Off by default: only sectors touched by the firmware are erased",
                        "默认关闭：仅擦除固件覆盖的扇区，速度更快",
                    ));
                ui.add_enabled_ui(!self.flash_chip_erase, |ui| {
                    ui.checkbox(
                        &mut self.flash_smart_skip,
                        tr("Skip unchanged sectors", "跳过未变化扇区"),
                    )
                    .on_hover_text(tr(
                        "Compares each sector before erasing; skips erase/write for identical sectors",
                        "擦除前先比对扇区，内容一致时直接跳过擦除与写入（无线烧录更省时且减磨损）",
                    ));
                });
            });
        });

        let can_flash = self.usable() && !self.sampling && !self.starting && !self.flash_busy;
        let disabled_tip = if self.flash_busy {
            tr("Flashing in progress", "正在烧录中")
        } else if !self.connected {
            tr("No probe connected yet", "还没有连接探针")
        } else if self.share.is_some() {
            tr("Stop USB DAP sharing first", "请先停止共享为 USB DAP")
        } else if !self.target_connected {
            tr("No target connected", "未连接目标")
        } else {
            tr("Stop sampling before flashing", "烧录前请先停止采样")
        };

        ui.horizontal(|ui| {
            if self.flash_busy {
                if ui.button(tr("Cancel", "取消")).clicked() {
                    self.flash_cancel.store(true, Ordering::Relaxed);
                }
                ui.add(egui::Spinner::new());
            } else {
                if ui
                    .add_enabled(can_flash, egui::Button::new(tr("Flash & verify", "烧录并校验")))
                    .on_disabled_hover_text(disabled_tip)
                    .on_hover_text(tr(
                        "Programs STM32F4 Flash over USB or wireless RadioLink, verifies every word + CRC-32",
                        "经有线 USB 或无线 RadioLink 烧录 STM32F4 Flash，并逐字回读 + CRC-32 校验",
                    ))
                    .clicked()
                {
                    self.start_flash();
                }
                if ui
                    .add_enabled(can_flash, egui::Button::new(tr("Verify only", "仅校验")))
                    .on_disabled_hover_text(disabled_tip)
                    .on_hover_text(tr(
                        "Read-only compare of Flash against firmware image (no erase or write)",
                        "仅回读比对 Flash 与固件镜像（不解锁、不擦除、不写入）",
                    ))
                    .clicked()
                {
                    self.start_verify();
                }
            }
        });

        if let Some(p) = &self.flash_progress {
            ui.add(egui::ProgressBar::new(p.fraction.clamp(0.0, 1.0)).show_percentage());
            ui.label(RichText::new(&p.message).small());
        } else if let Some(res) = &self.flash_result {
            match res {
                Ok(r) => {
                    let p = theme::Palette::current(ui);
                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("PASS").strong().color(p.pass));
                        let detail = if r.verify_only {
                            trf!(
                                "{} ({} KiB) · Verify only · CRC32 0x{:08X} · {:.2}s",
                                "{}（{} KiB）· 仅校验一致 · CRC32 0x{:08X} · {:.2}s",
                                r.chip,
                                r.flash_kb,
                                r.crc32_actual,
                                r.elapsed.as_secs_f32()
                            )
                        } else {
                            let skip_note = if r.sectors_skipped > 0 {
                                trf!(" · {} skipped", " · 跳过 {} 扇区", r.sectors_skipped)
                            } else {
                                String::new()
                            };
                            trf!(
                                "{} ({} KiB) · {} bytes · {} sectors{} · CRC32 0x{:08X} · {:.2}s{}",
                                "{}（{} KiB）· 写入 {} 字节 · 擦除 {} 扇区{} · CRC32 0x{:08X} · {:.2}s{}",
                                r.chip,
                                r.flash_kb,
                                r.bytes_written,
                                r.sectors_erased,
                                skip_note,
                                r.crc32_actual,
                                r.elapsed.as_secs_f32(),
                                if r.reset_done {
                                    tr(" · Reset", " · 已复位运行")
                                } else {
                                    ""
                                }
                            )
                        };
                        ui.label(RichText::new(detail).small());
                    });
                }
                Err(e) => theme::fail(ui, e),
            }
        } else {
            ui.label(
                RichText::new(tr(
                    "Supports STM32F405/407/415/417, F42x/43x, F401, F411",
                    "支持 STM32F405/407/415/417、F42x/43x、F401、F411",
                ))
                .weak()
                .small(),
            );
        }
    }
}
