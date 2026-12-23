//! The channel list and the editor for the selected channel.

use crate::{
    config::{Side, Style},
    doc::{Doc, Source, XSource},
    expr,
    plots::{PlotState, describe},
    theme::{ACCENTS, Ink, Theme},
};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, FontId, Id, Layout, Pos2, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui,
    pos2, vec2,
};

#[derive(Default)]
pub struct SidebarState {
    filter: String,
    pub selected: Option<usize>,
    /// Text being edited, so that a half-typed bit list is not lost.
    bits: (Option<usize>, String),
}

const ROW: f32 = 22.0;

pub fn show(doc: &mut Doc, st: &mut SidebarState, plots: &mut PlotState, ui: &mut Ui, theme: &Theme) {
    st.selected = st.selected.filter(|i| *i < doc.channels.len());
    if st.selected.is_some() {
        let frame = egui::Frame::new().fill(theme.mantle);
        egui::Panel::bottom("inspector").frame(frame).resizable(false).show_separator_line(false).show(ui, |ui| {
            inspector(doc, st, ui, theme);
        });
    }
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.label("x axis");
        x_picker(doc, ui);
    });
    ui.horizontal(|ui| {
        let add = ui.button("+ Formula").on_hover_text("Add a channel computed from others");
        ui.add(TextEdit::singleline(&mut st.filter).hint_text("Filter channels").desired_width(f32::INFINITY));
        if add.clicked() {
            st.selected = Some(doc.add_computed());
            doc.refresh();
        }
    });
    ui.add_space(2.0);
    egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let needle = st.filter.to_lowercase();
        let groups = doc.plots.len();
        let mut drop = None;
        for g in 0..=groups {
            let plot = (g < groups).then_some(g);
            let hit = |i: &usize| {
                let c = &doc.channels[*i];
                let column = if let Source::Column(n) = c.source { doc.columns[n].as_str() } else { "" };
                c.plot == plot
                    && (needle.is_empty()
                        || c.name.to_lowercase().contains(&needle)
                        || column.to_lowercase().contains(&needle))
            };
            let members: Vec<usize> = (0..doc.channels.len()).filter(hit).collect();
            if members.is_empty() {
                continue;
            }
            let title = plot.map_or("Other columns".to_owned(), |p| format!("Plot {}", p + 1));
            let area = ui.scope(|ui| {
                ui.add_space(8.0);
                let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 18.0), Sense::hover());
                let font = FontId::proportional(11.0);
                ui.painter().text(r.left_center() + vec2(4.0, 0.0), Align2::LEFT_CENTER, title, font, theme.overlay);
                for i in members {
                    row(doc, st, plots, ui, theme, i);
                }
            });
            if let Some(p) = plot
                && egui::DragAndDrop::has_payload_of_type::<usize>(ui.ctx())
                && ui.rect_contains_pointer(area.response.rect)
            {
                ui.painter().rect_stroke(area.response.rect, 6.0, Stroke::new(1.5, theme.accent()), StrokeKind::Inside);
                if let Some(i) = area.response.dnd_release_payload::<usize>() {
                    drop = Some((*i, p));
                }
            }
        }
        if let Some((i, p)) = drop {
            doc.move_to(i, p);
        }
    });
}

pub fn x_picker(doc: &mut Doc, ui: &mut Ui) {
    let current = doc.x.as_ref().map_or("Choose …".to_owned(), |x| x.name.clone());
    let source = doc.x.as_ref().map(|x| x.source);
    let mut pick = None;
    egui::ComboBox::from_id_salt("x axis").selected_text(current).width(ui.available_width()).truncate().show_ui(
        ui,
        |ui| {
            for (s, name, note) in doc.x_candidates() {
                if ui.selectable_label(source == Some(s), name).on_hover_text(note).clicked() {
                    pick = Some(s);
                }
            }
        },
    );
    if let Some(s) = pick {
        doc.set_x(s);
    }
}

/// Fills the window until an x axis is chosen.
pub fn choose_x(doc: &mut Doc, ui: &mut Ui, theme: &Theme) {
    let mut pick = None;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.12).min(90.0));
        ui.heading("Which column is the x axis?");
        ui.label("No time column was found in this file.");
        ui.add_space(14.0);
        ui.allocate_ui(vec2(440.0, ui.available_height() - 20.0), |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (s, name, note) in doc.x_candidates() {
                    let (r, response) = ui.allocate_exact_size(vec2(440.0, 32.0), Sense::click());
                    let response = response.on_hover_cursor(CursorIcon::PointingHand);
                    let fill = if response.hovered() { theme.surface0 } else { theme.base };
                    let edge = if s == XSource::Row { theme.accent() } else { theme.surface0 };
                    ui.painter().rect(r, 6.0, fill, Stroke::new(1.0, edge), StrokeKind::Inside);
                    let p = ui.painter().with_clip_rect(r.shrink(6.0));
                    p.text(
                        r.left_center() + vec2(12.0, 0.0),
                        Align2::LEFT_CENTER,
                        name,
                        FontId::proportional(13.0),
                        theme.text,
                    );
                    p.text(
                        r.right_center() - vec2(12.0, 0.0),
                        Align2::RIGHT_CENTER,
                        note,
                        FontId::proportional(11.5),
                        theme.overlay,
                    );
                    if response.clicked() {
                        pick = Some(s);
                    }
                }
            });
        });
    });
    if let Some(s) = pick {
        doc.set_x(s);
    }
}

fn row(doc: &mut Doc, st: &mut SidebarState, plots: &mut PlotState, ui: &mut Ui, theme: &Theme, i: usize) {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::hover());
    if !ui.is_rect_visible(r) {
        return;
    }
    let response = ui.interact(r, Id::unique(("channel", i)), Sense::click_and_drag());
    let swatch = Rect::from_center_size(pos2(r.left() + 13.0, r.center().y), vec2(11.0, 11.0));
    let eye = ui
        .interact(swatch.expand(5.0), Id::unique(("eye", i)), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    response.dnd_set_drag_payload(i);
    let c = &doc.channels[i];
    let selected = st.selected == Some(i);
    if selected || response.hovered() || eye.hovered() {
        let fill = if selected { theme.surface1 } else { theme.surface0 };
        ui.painter().rect_filled(r, 5.0, fill);
    }
    if c.visible && (response.hovered() || eye.hovered()) {
        plots.focus = Some(i);
    }
    let ink = theme.ink(c.ink);
    if c.visible {
        ui.painter().rect_filled(swatch, 3.5, ink);
    } else {
        ui.painter().rect_stroke(swatch.shrink(0.5), 3.5, Stroke::new(1.2, theme.surface2), StrokeKind::Inside);
    }
    let font = FontId::proportional(12.5);
    let mut right = r.right() - 8.0;
    if c.error().is_some() {
        let mark = ui.painter().text(pos2(right, r.center().y), Align2::RIGHT_CENTER, "!", font.clone(), theme.error());
        right = mark.left() - 6.0;
    } else if let (Some(row), true) = (plots.row, c.shown().is_some()) {
        let text = describe(doc, c, c.at(row));
        let text = ui.painter().layout_no_wrap(text, FontId::proportional(11.5), theme.subtext);
        let width = text.size().x.min(r.width() * 0.45);
        let clip = Rect::from_min_max(pos2(right - width, r.top()), pos2(right, r.bottom()));
        ui.painter().with_clip_rect(clip).galley(
            pos2(right - width, r.center().y - text.size().y / 2.0),
            text,
            theme.subtext,
        );
        right -= width + 6.0;
    }
    let color = if c.visible { theme.text } else { theme.overlay };
    let left = r.left() + 26.0;
    single_line(ui, pos2(left, r.center().y), &c.name, font, color, right - left);

    let source = match &c.source {
        Source::Column(n) => doc.columns[*n].clone(),
        Source::Formula(f) => format!("= {f}"),
    };
    let show = eye.clicked() || response.double_clicked();
    if response.clicked() {
        st.selected = if selected { None } else { Some(i) };
    }
    if !response.dragged() {
        response.on_hover_text(source);
    }
    if show {
        doc.place(i);
        doc.channels[i].visible ^= true;
        doc.refresh();
    }
}

fn single_line(ui: &Ui, at: Pos2, text: &str, font: FontId, color: Color32, width: f32) {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    let g = ui.painter().layout_job(job);
    ui.painter().galley(at - vec2(0.0, g.size().y / 2.0), g, color);
}

fn inspector(doc: &mut Doc, st: &mut SidebarState, ui: &mut Ui, theme: &Theme) {
    let Some(i) = st.selected else { return };
    let mut recompute = false;
    let mut redraw = false;
    let mut move_to = None;
    let mut delete = false;
    let lookups: Vec<String> = doc.lookup_names().cloned().collect();
    let plot_count = doc.plots.len();
    let others: Vec<String> =
        doc.channels.iter().enumerate().filter(|(n, _)| *n != i).map(|(_, c)| c.name.clone()).collect();
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let c = &mut doc.channels[i];
        let ink = theme.ink(c.ink);
        let button = ui.add(egui::Button::new("").fill(ink).min_size(vec2(22.0, 22.0))).on_hover_text("Colour");
        egui::Popup::menu(&button).show(|ui| {
            egui::Grid::new("accents").spacing(vec2(4.0, 4.0)).show(ui, |ui| {
                for (n, name) in ACCENTS.iter().enumerate() {
                    let accent = Ink::Accent(n as u8);
                    let b = egui::Button::new("").fill(theme.ink(accent)).min_size(vec2(22.0, 22.0));
                    if ui.add(b).on_hover_text(*name).clicked() {
                        c.ink = accent;
                        redraw = true;
                    }
                    if n % 7 == 6 {
                        ui.end_row();
                    }
                }
            });
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button("×").on_hover_text("Close").clicked() {
                st.selected = None;
            }
            ui.add(TextEdit::singleline(&mut c.name).desired_width(f32::INFINITY).hint_text("Name"));
        });
    });

    if let Source::Formula(f) = &mut doc.channels[i].source {
        let edit = TextEdit::multiline(f).desired_rows(2).desired_width(f32::INFINITY).hint_text("e.g. outlet - inlet");
        recompute |= ui.add(edit).on_hover_text(expr::HELP).changed();
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("insert").selected_text("Insert channel").width(130.0).show_ui(ui, |ui| {
                for name in &others {
                    if ui.selectable_label(false, name).clicked() {
                        if !f.is_empty() && !f.ends_with([' ', '(']) {
                            f.push(' ');
                        }
                        let plain = name.chars().all(|c| c.is_alphanumeric() || matches!(c, '_' | '.'))
                            && !name.starts_with(|c: char| c.is_ascii_digit() || c == '.')
                            && name != "t";
                        *f += &if plain { name.clone() } else { format!("\"{name}\"") };
                        recompute = true;
                    }
                }
            });
            delete = ui.button("Delete").clicked();
        });
        if let Some(e) = doc.channels[i].error() {
            ui.colored_label(theme.error(), e);
        }
    }

    let c = &mut doc.channels[i];
    egui::Grid::new("fields").num_columns(4).spacing(vec2(8.0, 5.0)).show(ui, |ui| {
        ui.label("Style");
        let current = Style::ALL.iter().find(|s| s.0 == c.style).map_or("", |s| s.1);
        egui::ComboBox::from_id_salt("style").selected_text(current).width(58.0).show_ui(ui, |ui| {
            for (s, name) in Style::ALL {
                recompute |= ui.selectable_value(&mut c.style, s, name).changed();
            }
        });
        ui.label("Unit");
        ui.add(TextEdit::singleline(&mut c.unit).desired_width(56.0));
        ui.end_row();

        ui.label("Plot");
        let current = c.plot.map_or("–".to_owned(), |p| (p + 1).to_string());
        egui::ComboBox::from_id_salt("plot").selected_text(current).width(58.0).show_ui(ui, |ui| {
            for p in 0..plot_count {
                if ui.selectable_label(c.plot == Some(p), format!("Plot {}", p + 1)).clicked() {
                    move_to = Some(p);
                }
            }
            if ui.selectable_label(false, "New plot").clicked() {
                move_to = Some(plot_count);
            }
        });
        if c.style.on_axis() {
            ui.label("Axis");
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 2.0;
                redraw |= ui.selectable_value(&mut c.side, Side::Left, "Left").changed();
                redraw |= ui.selectable_value(&mut c.side, Side::Right, "Right").changed();
            });
        }
        ui.end_row();

        if !lookups.is_empty() {
            ui.label("Lookup");
            let current = c.lookup.clone().unwrap_or_else(|| "None".into());
            egui::ComboBox::from_id_salt("lookup").selected_text(current).width(58.0).show_ui(ui, |ui| {
                redraw |= ui.selectable_value(&mut c.lookup, None, "None").changed();
                for l in &lookups {
                    redraw |= ui.selectable_value(&mut c.lookup, Some(l.clone()), l).changed();
                }
            });
            ui.end_row();
        }
    });
    if c.style == Style::Bits {
        if st.bits.0 != Some(i) {
            let lines = c.bits.iter().map(|(b, n)| format!("{b} {n}")).collect::<Vec<_>>();
            st.bits = (Some(i), lines.join("\n"));
        }
        let edit = TextEdit::multiline(&mut st.bits.1).desired_rows(3).desired_width(f32::INFINITY);
        let hint = "One bit per line, e.g.\n0 Pump on\n3 Fault";
        if ui.add(edit.hint_text(hint)).changed() {
            let parse = |l: &str| {
                let (bit, name) = l.trim().split_once(' ').unwrap_or((l.trim(), ""));
                Some((bit.trim_end_matches([':', '=']).parse().ok().filter(|b| *b < 64)?, name.trim().to_owned()))
            };
            c.bits = st.bits.1.lines().filter_map(parse).collect();
            recompute = true;
        }
    }
    ui.add_space(4.0);

    if delete {
        doc.channels.remove(i);
        st.selected = None;
        st.bits.0 = None;
        doc.prune();
        doc.refresh();
    } else if let Some(p) = move_to {
        doc.move_to(i, p);
    } else if recompute {
        doc.invalidate(i);
    } else if redraw {
        doc.revision += 1;
    }
}
