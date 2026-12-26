//! The cards that a right-click on an axis opens: exact limits, and how to read the times of a file.

use crate::{
    axis::{self, XKind},
    config::Side,
    doc::{Doc, Range},
    plots::{self, PlotState},
    theme::Theme,
    time::{Backwards, Length},
    zone::Zone,
};
use eframe::egui::{self, Id, Key, Popup, PopupCloseBehavior, Response, RichText, TextEdit, Ui};

const FIELD: f32 = 150.0;

/// A field that takes effect with Enter or when it loses the focus. Returns the new text.
fn field(ui: &mut Ui, theme: &Theme, id: Id, now: &str, hint: &str, valid: impl Fn(&str) -> bool) -> Option<String> {
    let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or_else(|| now.to_owned());
    let wrong = !text.trim().is_empty() && !valid(&text);
    let edit = TextEdit::singleline(&mut text)
        .align(egui::Align2::LEFT_CENTER)
        .id(id)
        .hint_text(hint)
        .text_color_opt(wrong.then_some(theme.error()));
    let r = ui.add(edit.desired_width(FIELD).margin(egui::vec2(8.0, 4.0)));
    if r.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, text.clone()));
    }
    if r.lost_focus() {
        ui.data_mut(|d| d.remove::<String>(id));
        let given_up = ui.input(|i| i.key_pressed(Key::Escape));
        return (!given_up && !wrong && text != now).then_some(text);
    }
    None
}

fn card(r: &Response, width: f32, add: impl FnOnce(&mut Ui)) {
    let popup = Popup::context_menu(r).close_behavior(PopupCloseBehavior::CloseOnClickOutside);
    popup.show(|ui| {
        ui.set_min_width(width);
        add(ui);
    });
}

fn title(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.label(RichText::new(text).small().color(theme.overlay));
}

fn row(ui: &mut Ui, theme: &Theme, name: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        let (r, _) = ui.allocate_exact_size(egui::vec2(38.0, 22.0), egui::Sense::hover());
        let font = egui::TextStyle::Body.resolve(ui.style());
        ui.painter().text(r.left_center(), egui::Align2::LEFT_CENTER, name, font, theme.subtext);
        add(ui);
    });
}

pub fn x_card(doc: &mut Doc, st: &mut PlotState, theme: &Theme, r: &Response) {
    card(r, 210.0, |ui| {
        let Some(x) = &doc.x else { return };
        let (kind, step, decimals) = (x.kind, x.step, x.decimals);
        let last = x.values.last().filter(|_| x.sorted());
        let turned = x.turned;
        let timed = matches!(kind, XKind::Time { dated: true, .. });
        title(ui, theme, "x axis");
        let mut view = None;
        for (n, name) in ["From", "To"].into_iter().enumerate() {
            let now = if n == 0 { doc.view.0 } else { doc.view.1 };
            // The view may end between two samples, further apart than the text can tell.
            let fine = step.min((doc.view.1 - doc.view.0) / 1000.0);
            let text = axis::write_x(kind, now, if step >= 1.0 && fine > 0.01 { step } else { fine }, decimals.max(3));
            row(ui, theme, name, |ui| {
                let read = |t: &str| axis::read_x(kind, t, now);
                let new = field(ui, theme, Id::unique(("limit of x", n)), &text, "", |t| read(t).is_some());
                if let Some(at) = new.and_then(|t| read(&t)) {
                    view = Some(if n == 0 { (at, doc.view.1) } else { (doc.view.0, at) });
                }
            });
        }
        let full = doc.full_view();
        // The latest rows may be in a file that is not loaded.
        let last = last.map(|last| if doc.folder.is_some() { full.1 } else { last });
        if let Some(last) = last.filter(|_| matches!(kind, XKind::Time { .. })) {
            let spans = [("hour", 3600.0), ("day", 86_400.0), ("week", 604_800.0)];
            let shorter: Vec<_> = spans.into_iter().filter(|(_, s)| *s < full.1 - full.0).collect();
            if !shorter.is_empty() {
                row(ui, theme, "Last", |ui| {
                    for (name, span) in shorter {
                        if ui.button(name).clicked() {
                            view = Some((last - span, last));
                        }
                    }
                });
            }
        }
        if let Some(view) = view {
            plots::look_at(doc, st, view);
        }
        if timed {
            ui.separator();
            time_menus(doc, ui, theme, turned);
        }
    });
}

/// How to read the times. Few files need that, so it is one step away.
fn time_menus(doc: &mut Doc, ui: &mut Ui, theme: &Theme, turned: bool) {
    let mut time = doc.time.clone();
    crate::theme::menu(ui, "Time zone", |ui| {
        let spelled = doc.x.as_ref().is_some_and(|x| x.zoned);
        let hint = if spelled { "The offset that the file spells out" } else { "The file does not name a time zone" };
        if ui.selectable_label(time.zone.is_none(), "As in the file").on_hover_text(hint).clicked() {
            time.zone = None;
        }
        for (zone, name) in [(Zone::UTC, "UTC"), (Zone::Local, "Local time")] {
            let r = ui.selectable_label(time.zone == Some(zone), name);
            let r = if spelled { r } else { r.on_hover_text("Takes the times in the file for UTC") };
            if r.clicked() {
                time.zone = Some(zone);
            }
        }
        if let Some(zone @ Zone::Fixed(_)) = time.zone.filter(|z| *z != Zone::UTC) {
            let _ = ui.selectable_label(true, format!("UTC{}", String::from(zone)));
        }
    });
    crate::theme::menu(ui, "Correct the clock", |ui| {
        ui.set_min_width(190.0);
        ui.label(RichText::new("Add to all times, such as -1h or 2min 30s").small().color(theme.overlay));
        let now = time.shift.map(String::from).unwrap_or_default();
        let read = |t: &str| Length::try_from(t.to_owned()).ok();
        let new = field(ui, theme, Id::unique("correct the clock"), &now, "0s", |t| read(t).is_some());
        if let Some(text) = new {
            time.shift = read(&text).filter(|l| l.0 != 0);
        }
    });
    // With a part of a folder, they are always sorted.
    if turned && doc.folder.is_none() {
        crate::theme::menu(ui, "Times that jump back", |ui| {
            let ways = [
                (None, "Automatic", "Sort if that leaves no overlap or if it happens often, or else go on"),
                (Some(Backwards::Sort), "Sort the rows", "The rows are out of order"),
                (Some(Backwards::Continue), "Go on after them", "The clock was set back"),
            ];
            for (way, name, hint) in ways {
                if ui.selectable_label(time.backwards == way, name).on_hover_text(hint).clicked() {
                    time.backwards = way;
                }
            }
        });
    }
    if time != doc.time {
        doc.set_time(time);
    }
}

pub fn y_card(doc: &mut Doc, st: &mut PlotState, theme: &Theme, r: &Response, plot: usize, side: Side) {
    card(r, 200.0, |ui| {
        let k = side as usize;
        let mut fixed = doc.plots[plot].axes[k].fixed;
        let before = fixed;
        let shown = doc.fitted(plot, side, None);
        title(ui, theme, if side == Side::Left { "Left axis" } else { "Right axis" });
        let id = |name: &str| Id::unique(("axis", plot, k, name));
        for (name, limit, now) in [("Max", &mut fixed.1, shown.1), ("Min", &mut fixed.0, shown.0)] {
            row(ui, theme, name, |ui| {
                let text = limit.map(|v| v.to_string()).unwrap_or_default();
                let hint = format!("automatic: {}", axis::value(now, None, 9, shown.1 - shown.0));
                let new = field(ui, theme, id(name), &text, &hint, |t| axis::read_number(t).is_some());
                if let Some(text) = new {
                    *limit = axis::read_number(&text);
                }
            });
        }
        row(ui, theme, "Label", |ui| {
            let axis = &doc.plots[plot].axes[k];
            let now = axis.label.as_ref().map(|l| l.get().to_owned()).unwrap_or_default();
            let units = plots::axis_units(doc, plot, side);
            if let Some(text) = field(ui, theme, id("label"), &now, &units, |_| true) {
                let text = text.trim();
                doc.plots[plot].axes[k].label = (!text.is_empty()).then(|| text.into());
                doc.revision += 1;
            }
        });
        let mut ignore = doc.plots[plot].axes[k].ignore_outliers;
        let hint = "Values that are far away from nearly all others do not count for the scale";
        if ui.checkbox(&mut ignore, "Ignore outliers").on_hover_text(hint).changed() {
            st.jump_from(doc);
            let axis = &mut doc.plots[plot].axes[k];
            (axis.ignore_outliers, axis.manual) = (ignore, false);
            doc.revision += 1;
        }
        if fixed != before && in_order(fixed) {
            st.jump_from(doc);
            let axis = &mut doc.plots[plot].axes[k];
            (axis.fixed, axis.manual) = (fixed, false);
            doc.revision += 1;
        }
    });
}

/// Of a plot. Without anything to choose, there is no menu.
pub fn plot_menu(doc: &mut Doc, r: &Response, plot: usize) {
    let hidden = doc.plots.iter().filter(|p| p.hidden).count();
    let shown = doc.plots.len() - hidden;
    if shown < 2 && hidden == 0 {
        return;
    }
    Popup::context_menu(r).show(|ui| {
        if shown > 1 && ui.button("Hide this plot").clicked() {
            doc.plots[plot].hidden = true;
            doc.revision += 1;
        }
        if hidden > 0 {
            show_plots(doc, ui);
        }
    });
}

/// A button to bring the hidden plots back.
pub fn show_plots(doc: &mut Doc, ui: &mut Ui) {
    let hidden = doc.plots.iter().filter(|p| p.hidden).count();
    let text = if hidden == 1 { "Show the hidden plot".to_owned() } else { format!("Show {hidden} hidden plots") };
    if ui.button(text).clicked() {
        doc.plots.iter_mut().for_each(|p| p.hidden = false);
        doc.revision += 1;
    }
}

fn in_order(limits: (Option<f64>, Option<f64>)) -> bool {
    let (Some(lo), Some(hi)): (Option<f64>, Option<f64>) = limits else { return true };
    lo < hi
}

/// The part of the x axis from one position to another, whichever comes first.
pub fn ordered(r: Range) -> Range {
    if r.0 <= r.1 { r } else { (r.1, r.0) }
}
