//! 中间的监视表：开关、分频、所在图、当前值、写入、删除。

use eframe::egui::{self, RichText};
use xrdap::lang::tr;

use crate::gui::app::App;
use crate::gui::plot::MAX_CHARTS;
use crate::gui::theme::Palette;
use crate::gui::worker::Cmd;

impl App {
    pub(crate) fn ui_watches(&mut self, ui: &mut egui::Ui) {
        use egui_extras::{Column, TableBuilder};
        let frozen = self.sampling || self.starting;
        let palette = Palette::current(ui);
        let mut remove = None;
        let mut writes = Vec::new();
        let row_h = ui.spacing().interact_size.y + 2.0;
        let watches = &mut self.watches;
        let max_h = ui.available_height();
        // 后三列的宽度：当前值（初始宽度）、输入框、输入框加“写入”按钮、“删除”按钮和备注的最小宽度。
        // 两个按钮的文字要完整显示，多出来的宽度由当前值一列和英文的输入框让出，
        // 整张表的最小宽度和按钮文字被截断时一样
        // Widths of the last three columns: the value (initial width), the field, the field with
        // its Write button, and the minimum for the Delete button and the note. Both button texts
        // show in full; the value column and, in English, the field give up the width for that, so
        // the table's minimum width is what it was when the button texts were truncated
        let (value_w, field_w, write_w, delete_w) = if xrdap::lang::chinese() {
            (140.0, 90.0, 148.0, 52.0)
        } else {
            (126.0, 76.0, 146.0, 68.0)
        };
        TableBuilder::new(ui)
            .id_salt("watches")
            .striped(true)
            .resizable(true)
            .auto_shrink([false, true])
            .max_scroll_height(max_h)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::exact(40.0))
            .column(Column::initial(150.0).at_least(60.0).clip(true))
            .column(Column::initial(70.0).at_least(40.0).clip(true))
            .column(Column::exact(50.0))
            .column(Column::exact(44.0))
            .column(Column::initial(value_w).at_least(60.0).clip(true))
            .column(Column::exact(write_w))
            .column(Column::remainder().at_least(delete_w).clip(true))
            .header(row_h, |mut h| {
                for title in [
                    "",
                    tr("Variable", "变量"),
                    tr("Type", "类型"),
                    tr("Div", "分频"),
                    tr("Chart", "图"),
                    tr("Value", "当前值"),
                    tr("Write", "写入"),
                    "",
                ] {
                    h.col(|ui| {
                        ui.strong(title);
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, watches.len(), |mut row| {
                    let i = row.index();
                    let w = &mut watches[i];
                    row.col(|ui| {
                        ui.checkbox(&mut w.show, "")
                            .on_hover_text(tr("Plot the curve", "画曲线"));
                        let (rect, _) =
                            ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                        ui.painter()
                            .rect_filled(rect, 0.0, palette.channel(w.channel));
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(&w.target.name)
                                .selectable(false)
                                .truncate(),
                        )
                        .on_hover_text(w.target.location());
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::Label::new(RichText::new(&w.target.ty.name).weak())
                                .selectable(false)
                                .truncate(),
                        );
                    });
                    row.col(|ui| {
                        ui.add_enabled(
                            !frozen,
                            egui::DragValue::new(&mut w.div).range(1..=65535).speed(0.2),
                        )
                        .on_hover_text(tr("Sample every N ticks", "每几拍采一次"));
                    });
                    row.col(|ui| {
                        ui.add(
                            egui::DragValue::new(&mut w.chart)
                                .range(1..=MAX_CHARTS)
                                .speed(0.05),
                        )
                        .on_hover_text(tr(
                            "The chart to plot on; the charts share a linked time axis",
                            "画在第几张图，几张图的时间轴联动",
                        ));
                    });
                    row.col(|ui| {
                        // 值刚变过时短暂高亮
                        if let Some(t) = w.changed_at {
                            let age = t.elapsed().as_secs_f32();
                            if age < 0.4 {
                                // 刚变过的值底色短暂加深（墨色，不用彩色）
                                let fade = (0.4 - age) / 0.4 * 0.15;
                                ui.painter().rect_filled(
                                    ui.max_rect(),
                                    0.0,
                                    palette.ink.gamma_multiply(fade),
                                );
                            }
                        }
                        let value = match (&w.latest, w.failed) {
                            (_, true) => RichText::new(tr("Read failed", "读取失败"))
                                .color(ui.visuals().error_fg_color),
                            (Some(b), _) => RichText::new(w.target.ty.format(b)).monospace(),
                            (None, _) => RichText::new("-").weak(),
                        };
                        ui.add(egui::Label::new(value).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut w.write_text)
                                .id_salt(("write", w.id))
                                .desired_width(field_w),
                        );
                        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        // 这个单元格里的按钮文字默认会被截成省略号（和列宽无关），所以指定完整显示
                        // A button's text in this cell is truncated to an ellipsis by default, whatever
                        // the column width, so it is told to show in full
                        let write = egui::Button::new(tr("Write", "写入"))
                            .small()
                            .wrap_mode(egui::TextWrapMode::Extend);
                        if ui.add(write).clicked() || enter {
                            writes.push(i);
                        }
                    });
                    row.col(|ui| {
                        if ui
                            .add_enabled(
                                !frozen,
                                egui::Button::new(tr("Delete", "删除"))
                                    .small()
                                    .wrap_mode(egui::TextWrapMode::Extend),
                            )
                            .on_hover_text(tr("Remove", "移除"))
                            .clicked()
                        {
                            remove = Some(i);
                        }
                        ui.add(
                            egui::Label::new(RichText::new(&w.note).small())
                                .selectable(false)
                                .truncate(),
                        )
                        .on_hover_text(&w.note);
                    });
                });
            });
        if let Some(i) = remove {
            let removed = self.watches.remove(i);
            self.prune_derived_for(removed.id);
        }
        for i in writes {
            if !self.usable() {
                self.watches[i].note = if self.share.is_some() {
                    tr("The probe is shared as USB DAP", "探针正在共享为 USB DAP").into()
                } else if self.connected {
                    tr("No target connected", "未连接目标").into()
                } else {
                    tr("Not connected yet", "还没有连接").into()
                };
                continue;
            }
            let w = &mut self.watches[i];
            match w.target.ty.parse(&w.write_text) {
                Ok(bytes) => {
                    w.note = tr("Writing...", "写入中……").into();
                    let t = w.target.clone();
                    self.send(Cmd::Write(t, bytes));
                }
                Err(e) => w.note = e.to_string(),
            }
        }
    }
}
