//! The names of the channels: next to the plots, on top of them or above them, depending on the
//! layout. A swatch shows or hides its channel, a click on a name opens the editor, and dragging a
//! name moves the channel to another plot.

use crate::{
    config::{Side, Style},
    doc::{Channel, Doc, Source, Use, XSource},
    expr,
    layout::{Layout, medium, semibold},
    plots::{PlotRects, PlotState, bit_label, describe},
    theme::{ACCENTS, Ink, Theme},
};
use eframe::egui::{
    self, Align, Align2, Color32, CursorIcon, DragAndDrop, FontId, Galley, Id, Key, Popup, PopupCloseBehavior, Pos2,
    Rangef, Rect, Sense, Stroke, StrokeKind, TextEdit, Ui, UiBuilder, pos2, vec2,
};
use std::{fmt::Debug, hash::Hash, sync::Arc};

#[derive(Default)]
pub struct State {
    filter: String,
    /// The channel in the editor and where that stands.
    edited: Option<(usize, Pos2)>,
    /// Opened in this frame: a tap on a trackpad may press and release in one.
    opened: bool,
    /// The editor opens beside names left of this and below others.
    pub beside: f32,
    /// Closed by the current press, which must not open it again.
    dismissed: Option<usize>,
    /// The formulas that use the channel being renamed, from before the first change.
    uses: Option<Vec<Use>>,
    /// Text being edited, so that a half-typed bit list is not lost.
    bits: (Option<usize>, String),
}

impl State {
    pub fn is_idle(&self) -> bool {
        self.edited.is_none()
    }

    fn open(&mut self, i: usize, at: Pos2) {
        (self.edited, self.opened, self.uses) = (Some((i, at)), true, None);
    }
}

/// Width of the column at first.
pub const COLUMN: f32 = 236.0;
const ROW: f32 = 23.0;

pub fn cut(ui: &Ui, text: String, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    ui.painter().layout_job(job)
}

/// Channels with a line on that axis, also hidden ones and those with an error.
fn lines_on(doc: &Doc, p: usize, side: Side) -> Vec<usize> {
    let on = |c: &Channel| c.on(p) && c.side == side && c.style.on_axis();
    (0..doc.channels.len()).filter(|i| on(&doc.channels[*i])).collect()
}

fn swatch(ui: &Ui, theme: &Theme, c: &Channel, at: Pos2, size: f32) {
    let r = Rect::from_center_size(at, vec2(size, size));
    if c.error().is_some() {
        ui.painter().text(at, Align2::CENTER_CENTER, "!", semibold(13.0), theme.error());
    } else if c.visible {
        ui.painter().rect_filled(r, size / 3.0, theme.ink(c.ink));
    } else {
        ui.painter().rect_stroke(r, size / 3.0, Stroke::new(1.2, theme.surface2), StrokeKind::Inside);
    }
}

fn toggle(doc: &mut Doc, i: usize) {
    doc.place(i);
    doc.channels[i].visible ^= true;
    doc.refresh();
}

/// Lets a name react to the pointer. Returns whether it is hovered.
pub fn react(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    name: Rect,
    swatch: Option<Pos2>,
    key: impl Hash + Debug,
    i: usize,
) -> bool {
    let id = Id::unique(("name", key));
    let r = ui.interact(name, id, Sense::click_and_drag()).on_hover_cursor(CursorIcon::PointingHand);
    r.dnd_set_drag_payload(i);
    let mut hovered = r.hovered();
    let clicked = r.clicked();
    if let Some(at) = swatch {
        let r = ui.interact(Rect::from_center_size(at, vec2(18.0, 18.0)), id.with("swatch"), Sense::click());
        let r = r.on_hover_cursor(CursorIcon::PointingHand);
        hovered |= r.hovered();
        if r.clicked() {
            toggle(doc, i);
        }
    }
    if hovered && doc.channels[i].visible {
        st.focus = Some(i);
    }
    if clicked && st.names.dismissed.take() != Some(i) {
        let at = if name.right() < st.names.beside {
            name.right_top() + vec2(10.0, 0.0)
        } else {
            name.left_bottom() + vec2(0.0, 8.0)
        };
        if st.names.edited.is_some_and(|e| e.0 == i) {
            st.names.edited = None;
        } else {
            st.names.open(i, at);
        }
    }
    if !r.dragged() && st.names.edited.is_none() {
        r.on_hover_text(match &doc.channels[i].source {
            Source::Column(n) => doc.columns[*n].clone(),
            Source::Formula(f) => format!("= {f}"),
        });
    }
    hovered
}

// ---------------------------------------------------------------- Paper

/// Names on translucent cards in the corners of the plot.
pub fn legend(doc: &mut Doc, st: &mut PlotState, ui: &Ui, theme: &Theme, p: usize, r: &PlotRects) {
    const ROW: f32 = 19.0;
    let t = Layout::Paper.tones(theme);
    let painter = ui.painter().clone();
    for side in [Side::Left, Side::Right] {
        let members = lines_on(doc, p, side);
        let room = ((r.lines.height() - 24.0) / ROW).max(1.0) as usize;
        if members.is_empty() || r.lines.height() < 20.0 {
            continue;
        }
        let shown = if members.len() > room { room.saturating_sub(1).max(1) } else { members.len() };
        let mut names: Vec<_> = members[..shown]
            .iter()
            .map(|i| {
                let c = &doc.channels[*i];
                let color = if c.visible { theme.text } else { theme.overlay };
                (cut(ui, c.name.clone(), FontId::proportional(12.0), color, r.lines.width() * 0.4), color)
            })
            .collect();
        if shown < members.len() {
            let more = format!("+{}", members.len() - shown);
            names.push((painter.layout_no_wrap(more, FontId::proportional(12.0), theme.overlay), theme.overlay));
        }
        let width = names.iter().map(|g| g.0.size().x).fold(0.0, f32::max) + 34.0;
        let min = match side {
            Side::Left => r.area.left_top() + vec2(8.0, 8.0),
            Side::Right => r.area.right_top() + vec2(-8.0 - width, 8.0),
        };
        let card = Rect::from_min_size(min, vec2(width, ROW * names.len() as f32 + 8.0));
        painter.rect(card, 6.0, t.plot.gamma_multiply(0.86), Stroke::new(1.0, t.edge), StrokeKind::Inside);
        for (n, (name, color)) in names.into_iter().enumerate() {
            let row = Rect::from_min_size(card.min + vec2(4.0, 4.0 + ROW * n as f32), vec2(width - 8.0, ROW));
            if n < shown {
                let i = members[n];
                let at = pos2(row.left() + 9.0, row.center().y);
                if react(doc, st, ui, row, Some(at), ("legend", i), i) {
                    painter.rect_filled(row, 4.0, t.grid);
                }
                swatch(ui, theme, &doc.channels[i], at, 8.0);
            }
            painter.galley(pos2(row.left() + 19.0, row.center().y - name.size().y / 2.0), name, color);
        }
    }
}

// ---------------------------------------------------------------- Tracks

/// One plot's part of the column: lines from the top, lanes next to their lane.
pub fn track(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme, p: usize, r: &PlotRects, x: Rangef) {
    let on_lane = |i: usize| r.lanes.iter().any(|l| l.0 == i);
    let list: Vec<usize> = (0..doc.channels.len()).filter(|i| doc.channels[*i].on(p) && !on_lane(*i)).collect();
    let space = Rect::from_x_y_ranges(x, r.area.top() - 2.0..=r.lines.bottom().max(r.area.top() - 2.0));
    if !list.is_empty() && space.height() > 12.0 {
        // Rows move closer before they need to scroll.
        let height = (space.height() / list.len() as f32).clamp(18.0, ROW);
        ui.scope_builder(UiBuilder::new().max_rect(space).id_salt(("track", p)), |ui| {
            egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for i in list {
                    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
                    if ui.is_rect_visible(row) {
                        track_row(doc, st, ui, theme, i, None, row);
                    }
                }
            });
        });
    }
    for (i, k, lane) in &r.lanes {
        // Hiding a channel in this frame takes its lanes away.
        let Some(bit) = doc.channels[*i].shown().map(|c| c.lanes[*k].bit) else { continue };
        track_row(doc, st, ui, theme, *i, Some(bit), Rect::from_x_y_ranges(x, lane.y_range()));
    }
}

/// `lane` is set for a row next to a lane and then holds its bit, if it shows one.
fn track_row(doc: &mut Doc, st: &mut PlotState, ui: &Ui, theme: &Theme, i: usize, lane: Option<Option<u8>>, row: Rect) {
    let painter = ui.painter();
    let dot = pos2(row.left() + 12.0, row.center().y);
    let bit = lane.flatten();
    if react(doc, st, ui, row, Some(dot), ("track", i, bit), i) {
        painter.rect_filled(row, 6.0, Layout::Tracks.tones(theme).edge.gamma_multiply(0.7));
    }
    let c = &doc.channels[i];
    let v = st.row.filter(|_| c.shown().is_some()).map(|row| c.at(row));
    let set = bit.zip(v).is_some_and(|(b, v)| !v.is_nan() && v as i64 as u64 >> b & 1 == 1);
    match lane {
        None => swatch(ui, theme, c, dot, 9.0),
        // Without the pointer on a plot, there is no value to show.
        Some(Some(_)) if !set && v.is_some() => {
            painter.circle_stroke(dot, 2.5, Stroke::new(1.2, theme.surface2));
        }
        Some(_) => {
            painter.circle_filled(dot, 3.0, theme.ink(c.ink));
        }
    }
    let mut right = row.right() - 8.0;
    if let Some(v) = v.filter(|_| bit.is_none()) {
        let g = cut(ui, describe(doc, c, v), medium(12.5), theme.text, row.width() * 0.5);
        right -= g.size().x;
        painter.galley(pos2(right, row.center().y - g.size().y / 2.0), g, theme.text);
        right -= 8.0;
    }
    let name = bit.map_or_else(|| c.name.clone(), |b| bit_label(c, b));
    let color = match lane {
        _ if !c.visible => theme.overlay,
        Some(_) if !set => theme.subtext,
        _ => theme.text,
    };
    let size: f32 = if lane.is_some() { 12.0 } else { 13.0 };
    let left = row.left() + 25.0;
    let g = cut(ui, name, FontId::proportional(size.min(row.height() * 0.72)), color, right - left);
    painter.galley(pos2(left, row.center().y - g.size().y / 2.0), g, color);
}

/// Below the column: more channels, and the x axis next to its labels.
pub fn foot(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme, r: Rect) {
    ui.scope_builder(UiBuilder::new().max_rect(r), |ui| {
        ui.horizontal(|ui| {
            let hidden = doc.channels.iter().filter(|c| !c.visible).count();
            let text = if hidden > 0 { format!("+ {hidden} more") } else { "+ Add".to_owned() };
            menu(doc, st, ui, theme, &text, false);
            x_picker(doc, ui);
        });
    });
}

// ---------------------------------------------------------------- Instrument

/// Height above the plots if the values stand next to the names, for want of room.
pub const COMPACT: f32 = 32.0;

/// Large values above the plot. `rest` is the row to show while the pointer is elsewhere.
pub fn readouts(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    theme: &Theme,
    p: usize,
    r: &PlotRects,
    rest: Option<usize>,
) {
    let painter = ui.painter().clone();
    let color = if st.row.is_some() { theme.text } else { theme.overlay };
    let compact = r.header.height() <= COMPACT;
    let ends = (r.header.left() + 18.0, r.header.right() - 18.0);
    let mut items = Vec::new();
    // The values get smaller before some are left out.
    for size in if compact { [14.0, 12.0] } else { [23.0, 16.0] } {
        items.clear();
        for side in [Side::Right, Side::Left] {
            let mut members = lines_on(doc, p, side);
            if side == Side::Right {
                // These are laid out from the right edge.
                members.reverse();
            }
            for i in members {
                let c = &doc.channels[i];
                if !c.visible {
                    continue;
                }
                let name = cut(ui, c.name.clone(), medium(12.0), theme.subtext, 220.0);
                let text = describe(doc, c, st.row.or(rest).map_or(f64::NAN, |row| c.at(row)));
                // Large values have the same space between their digits.
                let split = text.strip_suffix(c.unit.as_str()).and_then(|v| v.strip_suffix('\u{a0}'));
                let (value, unit) = split.map_or((text.as_str(), ""), |v| (v, c.unit.as_str()));
                let value = cut(ui, value.to_owned(), semibold(size), color, 260.0);
                let unit = painter.layout_no_wrap(unit.to_owned(), FontId::proportional(13.0), theme.subtext);
                let (above, below) = (name.size().x + 14.0, value.size().x + unit.size().x + 4.0);
                let width = if compact { above + 8.0 + below } else { above.max(below) };
                items.push((side, i, width, name, value, unit));
            }
        }
        if items.iter().map(|i| i.2 + 28.0).sum::<f32>() < ends.1 - ends.0 {
            break;
        }
    }
    let (mut left, mut right) = ends;
    let top = r.header.top() + 9.0;
    let mut missing = 0;
    for (side, i, width, name, value, unit) in items {
        if right - left < width + 40.0 {
            missing += 1;
            continue;
        }
        let x = if side == Side::Right { right - width } else { left };
        match side {
            Side::Right => right -= width + 28.0,
            Side::Left => left += width + 28.0,
        }
        let at = pos2(x + 4.0, top + name.size().y / 2.0);
        let rect = Rect::from_min_size(pos2(x, top), vec2(width, r.header.height() - 14.0));
        react(doc, st, ui, rect, Some(at), ("readout", i), i);
        swatch(ui, theme, &doc.channels[i], at, 8.0);
        let line = |g: &Galley| g.rows.first().map_or(0.0, |r| r.pos.y + r.glyphs.first().map_or(0.0, |g| g.pos.y));
        let (name_width, name_line) = (name.size().x, line(&name));
        painter.galley(pos2(x + 14.0, top), name, theme.subtext);
        // The value and its unit stand on one line, in compact cards with the name.
        let (x, base) = if compact { (x + name_width + 22.0, top + name_line) } else { (x, top + 14.0 + line(&value)) };
        painter.galley(pos2(x + value.size().x + 4.0, base - line(&unit)), unit, theme.subtext);
        let at = pos2(x, base - line(&value));
        painter.galley(at, value, color);
    }
    if missing > 0 {
        painter.text(
            pos2(left, r.header.center().y),
            Align2::LEFT_CENTER,
            format!("+{missing}"),
            medium(13.0),
            theme.overlay,
        );
    }
}

// ---------------------------------------------------------------- the menu

/// A button with a list of channels to switch on and off: the hidden ones, or `all`.
pub fn menu(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme, text: &str, all: bool) {
    let button = ui.button(egui::RichText::new(text).color(if all { theme.text } else { theme.subtext }));
    let popup = Popup::menu(&button).close_behavior(PopupCloseBehavior::CloseOnClickOutside);
    let below = button.rect.left_bottom() + vec2(0.0, 6.0);
    let mut edit = None;
    popup.show(|ui| {
        ui.set_width(250.0);
        if button.clicked() {
            st.names.filter.clear();
        }
        let filter = TextEdit::singleline(&mut st.names.filter).hint_text("Filter channels").margin(vec2(8.0, 4.0));
        ui.spacing_mut().button_padding = vec2(8.0, 3.0);
        let filter = ui.add(filter.desired_width(f32::INFINITY));
        if button.clicked() {
            filter.request_focus();
        }
        let needle = st.names.filter.to_lowercase();
        let hit = |c: &Channel| {
            let column = if let Source::Column(n) = c.source { doc.columns[n].as_str() } else { "" };
            (all || !c.visible) && (c.name.to_lowercase().contains(&needle) || column.to_lowercase().contains(&needle))
        };
        let mut found: Vec<usize> = (0..doc.channels.len()).filter(|i| hit(&doc.channels[*i])).collect();
        found.sort_by_key(|i| doc.channels[*i].plot.unwrap_or(usize::MAX));
        egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut group = None;
            for i in found {
                let plot = doc.channels[i].plot;
                if all && group != Some(plot) {
                    group = Some(plot);
                    let title = plot.map_or("Other columns".to_owned(), |p| format!("Plot {}", p + 1));
                    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::hover());
                    let at = r.left_bottom() + vec2(6.0, -4.0);
                    ui.painter().text(at, Align2::LEFT_BOTTOM, title, medium(11.0), theme.overlay);
                }
                let (row, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                let r = r.on_hover_cursor(CursorIcon::PointingHand);
                let pen = Rect::from_min_max(pos2(row.right() - 40.0, row.top()), row.max);
                let c = &doc.channels[i];
                if r.contains_pointer() {
                    ui.painter().rect_filled(row, 5.0, theme.surface0);
                    if c.visible {
                        let e = ui.interact(pen, r.id.with("edit"), Sense::click());
                        let e = e.on_hover_cursor(CursorIcon::PointingHand);
                        let color = if e.hovered() { theme.accent() } else { theme.subtext };
                        ui.painter().text(
                            pen.center(),
                            Align2::CENTER_CENTER,
                            "Edit",
                            FontId::proportional(12.0),
                            color,
                        );
                        if e.clicked() {
                            edit = Some(i);
                        }
                        st.focus = Some(i);
                    }
                }
                swatch(ui, theme, c, pos2(row.left() + 13.0, row.center().y), 9.0);
                let color = if c.visible { theme.text } else { theme.subtext };
                let g = cut(ui, c.name.clone(), FontId::proportional(13.0), color, row.width() - 72.0);
                ui.painter().galley(pos2(row.left() + 26.0, row.center().y - g.size().y / 2.0), g, color);
                if r.clicked() {
                    toggle(doc, i);
                }
            }
        });
        ui.separator();
        if ui.button("New formula …").on_hover_text("Add a channel computed from others").clicked() {
            edit = Some(doc.add_computed());
            doc.refresh();
        }
        if all {
            let name = doc.x.as_ref().map_or("choose …", |x| x.name.as_str());
            let text = format!("x axis: {name}");
            ui.menu_button(text, |ui| {
                egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| x_choices(doc, ui));
            });
        }
    });
    if let Some(i) = edit {
        Popup::close_all(ui.ctx());
        // The editor of the lower button would not fit below it; it moves up by itself.
        st.names.open(i, below);
    }
}

fn x_choices(doc: &mut Doc, ui: &mut Ui) {
    let source = doc.x.as_ref().map(|x| x.source);
    let mut pick = None;
    for (s, name, note) in doc.x_candidates() {
        if ui.selectable_label(source == Some(s), name).on_hover_text(note).clicked() {
            pick = Some(s);
        }
    }
    if let Some(s) = pick {
        doc.set_x(s);
    }
}

fn x_picker(doc: &mut Doc, ui: &mut Ui) {
    let current = doc.x.as_ref().map_or("Choose …".to_owned(), |x| x.name.clone());
    let combo = egui::ComboBox::from_id_salt("x axis").selected_text(current).width(ui.available_width()).truncate();
    combo.show_ui(ui, |ui| x_choices(doc, ui)).response.on_hover_text("The x axis");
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

// ---------------------------------------------------------------- moving and editing

/// Moves a dragged name to the plot it is dropped on, or to a new one below the last.
pub fn drop_target(doc: &mut Doc, ui: &Ui, theme: &Theme, bands: &[Rect], below: Rect) {
    let ctx = ui.ctx();
    let Some(i) = DragAndDrop::payload::<usize>(ctx).map(|i| *i).filter(|i| *i < doc.channels.len()) else { return };
    let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) else { return };
    let painter = ctx.layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::unique("dragged name")));
    let target = bands.iter().chain([&below]).position(|b| b.contains(pos));
    if let Some(p) = target {
        let r = if p < bands.len() { bands[p] } else { below };
        let accent = theme.accent();
        painter.rect(r, 8.0, accent.gamma_multiply(0.08), Stroke::new(1.5, accent), StrokeKind::Inside);
        if p == bands.len() {
            let label = Rect::from_center_size(r.center(), vec2(80.0, 24.0));
            painter.rect_filled(label, 6.0, theme.base);
            painter.text(r.center(), Align2::CENTER_CENTER, "New plot", medium(13.0), theme.text);
        }
    }
    let c = &doc.channels[i];
    let name = painter.layout_no_wrap(c.name.clone(), medium(12.5), theme.text);
    let chip = Rect::from_min_size(pos + vec2(12.0, 8.0), name.size() + vec2(34.0, 10.0));
    painter.rect(chip, 7.0, theme.base, Stroke::new(1.0, theme.surface2), StrokeKind::Inside);
    painter.circle_filled(pos2(chip.left() + 13.0, chip.center().y), 4.0, theme.ink(c.ink));
    painter.galley(chip.min + vec2(24.0, 5.0), name, theme.text);
    if ctx.input(|i| i.pointer.any_released()) {
        DragAndDrop::clear_payload(ctx);
        if let Some(p) = target {
            doc.move_to(i, p);
        }
    }
}

/// The card with the settings of the channel that was clicked.
pub fn editor(doc: &mut Doc, st: &mut State, ui: &Ui, theme: &Theme, layout: Layout) {
    let ctx = ui.ctx();
    let popup = Popup::is_any_open(ctx);
    let opened = std::mem::take(&mut st.opened);
    let pressed = ctx.input(|i| i.pointer.any_pressed()) && !opened;
    if pressed || !ctx.input(|i| i.pointer.any_down()) {
        st.dismissed = None;
    }
    let Some((i, at)) = st.edited.filter(|e| e.0 < doc.channels.len()) else {
        st.edited = None;
        return;
    };
    let fill = layout.tones(theme).plot;
    let frame = egui::Frame::window(&ctx.global_style()).fill(fill).inner_margin(12.0);
    let area = egui::Area::new(Id::unique("editor")).order(egui::Order::Middle).fixed_pos(at).constrain(true);
    let r = area.show(ctx, |ui| {
        frame.show(ui, |ui| {
            ui.set_width(258.0);
            // Fields need to be told apart from the card.
            ui.visuals_mut().text_edit_bg_color = Some(layout.tones(theme).window);
            ui.visuals_mut().widgets.inactive.weak_bg_fill = layout.tones(theme).window;
            ui.visuals_mut().widgets.inactive.bg_fill = layout.tones(theme).window;
            inspector(doc, st, i, ui, theme);
        });
    });
    let outside = ctx.input(|i| i.pointer.interact_pos()).is_some_and(|p| !r.response.rect.contains(p));
    // A list opened from the editor reaches beyond it.
    if !popup && ((pressed && outside) || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))) {
        st.edited = None;
        st.dismissed = pressed.then_some(i);
    }
}

fn inspector(doc: &mut Doc, st: &mut State, i: usize, ui: &mut Ui, theme: &Theme) {
    let mut recompute = false;
    let mut redraw = false;
    let mut move_to = None;
    let mut delete = false;
    let mut remove = false;
    let mut hide = false;
    let mut name = doc.channels[i].name.clone();
    let mut renamed = false;
    let lookups: Vec<String> = doc.lookup_names().cloned().collect();
    let plot_count = doc.plots.len();
    let others: Vec<String> =
        doc.channels.iter().enumerate().filter(|(n, _)| *n != i).map(|(_, c)| c.name.clone()).collect();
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
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            if ui.button("×").on_hover_text("Close").clicked() {
                st.edited = None;
            }
            let r = ui.add(TextEdit::singleline(&mut name).desired_width(f32::INFINITY).hint_text("Name"));
            renamed = r.changed();
            if !r.has_focus() && !renamed {
                st.uses = None;
            }
        });
    });
    if renamed {
        let uses = st.uses.get_or_insert_with(|| doc.uses(i));
        doc.rename(i, name, uses);
    }

    if let Source::Formula(f) = &mut doc.channels[i].source {
        let edit = TextEdit::multiline(f).desired_rows(2).desired_width(f32::INFINITY).hint_text("e.g. outlet - inlet");
        recompute |= ui.add(edit).on_hover_text(expr::HELP).changed();
        ui.horizontal(|ui| {
            egui::ComboBox::from_id_salt("insert").selected_text("Insert channel").width(150.0).show_ui(ui, |ui| {
                for name in &others {
                    if ui.selectable_label(false, name).clicked() {
                        if !f.is_empty() && !f.ends_with([' ', '(']) {
                            f.push(' ');
                        }
                        *f += &expr::reference(name).unwrap_or_else(|| name.clone());
                        recompute = true;
                    }
                }
            });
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
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let c = &doc.channels[i];
        hide = ui.button(if c.visible { "Hide" } else { "Show" }).clicked();
        if matches!(c.source, Source::Formula(_)) {
            delete = ui.button("Delete").clicked();
        } else {
            remove = ui.button("Remove from plot").clicked();
        }
    });

    if hide {
        toggle(doc, i);
    } else if remove {
        (doc.channels[i].plot, doc.channels[i].visible) = (None, false);
        st.edited = None;
        doc.prune();
        doc.refresh();
    } else if delete {
        doc.delete(i);
        st.edited = None;
        st.bits.0 = None;
    } else if let Some(p) = move_to {
        doc.move_to(i, p);
    } else if recompute {
        doc.invalidate(i);
    } else if redraw {
        doc.revision += 1;
    }
}
