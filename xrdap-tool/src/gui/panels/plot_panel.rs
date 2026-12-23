//! 中间下方：曲线。

use eframe::egui;
use xrdap::types::ScalarKind;

use crate::gui::app::App;
use crate::gui::plot::Curve;
use crate::gui::theme::Palette;

impl App {
    pub(crate) fn ui_plot(&mut self, ui: &mut egui::Ui) {
        let p = Palette::current(ui);
        let t_last = self.t_last.unwrap_or(0.0);
        let (x0, x1) = if !self.paused {
            let lo = (t_last - self.window_s).max(0.0);
            (lo, lo + self.window_s)
        } else {
            self.plot.last_bounds
        };
        let derived_data: Vec<_> = self
            .derived
            .iter()
            .map(|d| {
                (
                    d.id,
                    d.name.as_str(),
                    d.channel,
                    d.chart,
                    d.show,
                    self.derived_series_in_range(d, x0, x1),
                )
            })
            .collect();
        let mut curves: Vec<Curve> = self
            .watches
            .iter()
            .map(|w| Curve {
                id: w.id,
                name: &w.target.name,
                color: p.channel(w.channel),
                chart: w.chart,
                series: &w.series,
                float: matches!(w.target.ty.kind, ScalarKind::Float),
                show: w.show,
            })
            .collect();
        for (id, name, channel, chart, show, series) in &derived_data {
            curves.push(Curve {
                id: *id,
                name,
                color: p.channel(*channel),
                chart: *chart,
                series,
                float: true,
                show: *show,
            });
        }
        self.plot.ui_cursors(ui, &curves);
        let toggle = self
            .plot
            .ui_plots(ui, &curves, !self.paused, t_last, self.window_s);
        if let Some(id) = toggle {
            if let Some(w) = self.watches.iter_mut().find(|w| w.id == id) {
                w.show = !w.show;
            } else if let Some(d) = self.derived.iter_mut().find(|d| d.id == id) {
                d.show = !d.show;
            }
        }
    }
}
