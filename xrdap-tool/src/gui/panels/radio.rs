//! 探针的 1 对多无线配对槽位面板（RMLINK-S3 和 Lite 多槽固件支持；普通 1:1 或 Wi-Fi 探针自动收起）。

use eframe::egui::{self, Color32, RichText};
use xrdap::lang::tr;
use xrdap::raw::control::{RadioPairState, RadioRoleSetting as Role};
use xrdap::trf;

use super::super::app::App;
use super::super::theme;
use super::super::worker::{Cmd, RadioPanelData};

impl App {
    pub(super) fn ui_radio(&mut self, ui: &mut egui::Ui) {
        let mut cmd: Option<Cmd> = None;
        let show_panel = match &self.radio {
            Some(Ok(_)) => true,
            Some(Err(e)) if e.contains("不支持") || e.contains("does not support") => false,
            Some(Err(_)) => true,
            None => false,
        };
        if !show_panel {
            return;
        }
        ui.separator();
        egui::CollapsingHeader::new(tr("Radio Peers (1-to-N)", "无线配对（一对多）"))
            .id_salt("radio_peers")
            .default_open(true)
            .show(ui, |ui| match &self.radio {
                None => {
                    ui.label(RichText::new(tr("Reading", "读取中")).weak());
                }
                Some(Err(e)) => {
                    theme::fail(
                        ui,
                        trf!("Cannot read radio slots: {e}", "读取无线槽位失败：{e}"),
                    );
                    if ui
                        .add_enabled(
                            !self.radio_busy && !self.sampling,
                            egui::Button::new(tr("Refresh", "刷新")),
                        )
                        .clicked()
                    {
                        cmd = Some(Cmd::RadioRefresh);
                    }
                }
                Some(Ok(data)) => {
                    let state_str = if data.settings.pair_state == xrdap::RadioPairState::Running {
                        tr("pairing", "配对中")
                    } else if !data.settings.paired {
                        tr("unpaired", "未配对")
                    } else if data.settings.role_setting == xrdap::raw::control::RadioRoleSetting::Auto
                        && data.settings.role == xrdap::raw::control::RadioRole::Remote
                    {
                        tr("standby", "待命")
                    } else {
                        data.settings.role.text()
                    };
                    ui.label(
                        RichText::new(trf!(
                            "Mode: {} · Role: {} · Pair: {} · State: {} · Active slot [{}]",
                            "模式：{} · 角色：{} · 配对：{} · 状态：{} · 当前槽位 [{}]",
                            data.settings.role_setting.text(),
                            data.settings.role.text(),
                            data.settings.pair_state.text(),
                            state_str,
                            data.summary.active_slot
                        ))
                        .small(),
                    );
                    let disabled = self.radio_busy || self.sampling;
                    ui.add_enabled_ui(!disabled, |ui| {
                        cmd = role_buttons(ui, data).or_else(|| cycle_settings(ui, data));
                        ui.horizontal(|ui| {
                            if ui
                                .button(tr("Scan online", "扫描在线"))
                                .on_hover_text(tr(
                                    "Ping all occupied slots on the control channel without resetting active targets",
                                    "在控制信道无破坏性探测所有已配对槽位的在线状态与信号强度",
                                ))
                                .clicked()
                            {
                                cmd = Some(Cmd::RadioScan);
                            }
                            if ui.button(tr("Refresh", "刷新")).clicked() {
                                cmd = Some(Cmd::RadioRefresh);
                            }
                            if ui
                                .button(tr("Clear all", "清空全部"))
                                .on_hover_text(tr(
                                    "Forget pairing data in all 8 slots",
                                    "清除全部 8 个槽位的配对记录",
                                ))
                                .clicked()
                            {
                                cmd = Some(Cmd::RadioClear(None));
                            }
                            if self.radio_busy {
                                ui.add(egui::Spinner::new());
                            }
                        });
                        ui.add_space(4.0);
                        egui::Grid::new("radio_slots_grid")
                            .num_columns(5)
                            .spacing([6.0, 4.0])
                            .show(ui, |ui| {
                                for slot in &data.slots {
                                    let idx = slot.slot;
                                    let dot_color = if slot.active {
                                        if slot.valid {
                                            Color32::from_rgb(45, 220, 255)
                                        } else {
                                            Color32::from_rgb(255, 165, 30)
                                        }
                                    } else if slot.online {
                                        Color32::from_rgb(35, 235, 115)
                                    } else if slot.valid {
                                        Color32::from_rgb(45, 115, 255)
                                    } else {
                                        Color32::from_gray(95)
                                    };
                                    let label = if slot.active {
                                        RichText::new(format!("● [{idx}]")).color(dot_color).strong()
                                    } else {
                                        RichText::new(format!("● [{idx}]")).color(dot_color)
                                    };
                                    if ui
                                        .selectable_label(slot.active, label)
                                        .on_hover_text(tr("Switch to this slot", "切换到此槽位"))
                                        .clicked()
                                        && !slot.active
                                    {
                                        cmd = Some(Cmd::RadioSelect(slot.clone()));
                                    }

                                    let edit = &mut self.radio_aliases[usize::from(idx) & 7];
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(edit)
                                            .hint_text(tr("alias", "别名"))
                                            .desired_width(78.0),
                                    );
                                    let enter_save =
                                        resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    if enter_save || (*edit != slot.alias && ui.small_button(tr("Set", "改名")).clicked())
                                    {
                                        cmd = Some(Cmd::RadioSetAlias(slot.clone(), edit.clone()));
                                    }

                                    let info = if !slot.valid {
                                        tr("empty", "空").to_string()
                                    } else if let Some(r) = slot.rssi {
                                        format!("{}  {r}dBm", slot.short_uid())
                                    } else {
                                        slot.short_uid()
                                    };
                                    ui.label(RichText::new(info).monospace().small());

                                    if ui
                                        .small_button(tr("Pair", "配对"))
                                        .on_hover_text(tr(
                                            "Enter 10 s pairing writing into this slot",
                                            "进入 10 s 配对并将对端写入此槽位",
                                        ))
                                        .clicked()
                                    {
                                        cmd = Some(Cmd::RadioPair(Some(idx)));
                                    }

                                    if slot.valid && ui.small_button("×").clicked() {
                                        cmd = Some(Cmd::RadioClear(Some(idx)));
                                    } else if !slot.valid {
                                        ui.label("");
                                    }
                                    ui.end_row();
                                }
                            });
                    });
                }
            });
        if let Some(c) = cmd {
            if let Cmd::RadioPair(Some(idx)) = c {
                self.log(trf!(
                    "Starting 10 s pairing on slot [{idx}] (put the peer probe into pairing mode too)...",
                    "已开始在槽位 [{idx}] 配对（10 秒，请同时让对端进入配对）……"
                ));
            }
            self.radio_busy = true;
            self.send(c);
        }
    }
}

fn role_buttons(ui: &mut egui::Ui, data: &RadioPanelData) -> Option<Cmd> {
    let active = data.slots.iter().find(|slot| slot.active)?;
    let mut cmd = None;
    ui.horizontal_wrapped(|ui| {
        for (role, label) in [
            (Role::Local, tr("Wired", "本地有线")),
            (Role::Host, tr("Wireless host", "无线主机")),
            (Role::Remote, tr("Remote", "无线从机")),
            (Role::Auto, "AUTO"),
        ] {
            let enabled = role != data.settings.role_setting
                && data.settings.pair_state != RadioPairState::Running
                && (role != Role::Host || (active.valid && !data.settings.safe_mode));
            if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                cmd = Some(Cmd::RadioRoute(role, active.clone()));
            }
        }
    });
    cmd
}

fn cycle_settings(ui: &mut egui::Ui, data: &RadioPanelData) -> Option<Cmd> {
    let (mode, limit) = match &data.cycle {
        Ok(Some(policy)) => *policy,
        Ok(None) => return None,
        Err(error) => {
            ui.weak(error);
            return None;
        }
    };
    let mut selected = mode;
    let mut upper = limit;
    let labels = [
        tr("Paired only", "仅已配对槽位"),
        tr("All slots", "全部槽位"),
        tr("Custom limit", "自定义上限"),
    ];
    ui.add_enabled_ui(data.settings.pair_state != RadioPairState::Running, |ui| {
        ui.horizontal_wrapped(|ui| {
            ui.label(tr("Short press", "短按切换"));
            egui::ComboBox::from_id_salt("cycle-mode")
                .selected_text(labels[usize::from(selected)])
                .show_ui(ui, |ui| {
                    for (i, label) in labels.iter().enumerate() {
                        ui.selectable_value(&mut selected, i as u8, *label);
                    }
                });
            if selected == 2 {
                egui::ComboBox::from_id_salt("cycle-limit")
                    .width(82.0)
                    .selected_text(format!("1–{upper}"))
                    .show_ui(ui, |ui| {
                        for n in 1..=8 {
                            ui.selectable_value(&mut upper, n, format!("1–{n}"));
                        }
                    });
            }
        });
        ui.weak(tr(
            "Auto-saved. Select an empty slot below to pair.",
            "自动保存到探针。新增配对请在下方选择空槽。",
        ));
    });
    ((selected, upper) != (mode, limit)).then_some(Cmd::RadioCycle(selected, upper))
}
