//! The names of the channels: in a column next to the plots or, if that is folded, above or in them. A swatch
//! shows or hides its channel, or all others if Alt is held. A click on a name opens the editor, and dragging a name
//! moves the channel to another plot.

use crate::{
    axis::{self, XKind},
    config::{BitDetails, Side, Style, Text},
    doc::{Channel, Doc, Source, Use},
    expr,
    plots::{PlotRects, PlotState, describe, describe_at},
    theme::{ACCENTS, Ink, Theme, medium, semibold},
    timeline::XSource,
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
    /// The formula in the editor is new and waits for input.
    typing: bool,
    /// A new formula, which goes away if it stays empty.
    fresh: Option<usize>,
    /// The editor opens beside names left of this and below others.
    pub beside: f32,
    /// The pointer is a finger, which needs more room and scrolls instead of dragging names.
    pub touch: bool,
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
        self.bits.0 = None;
    }
}

/// Width of the column at first.
pub const COLUMN: f32 = 236.0;
const ROW: f32 = 23.0;
/// Width of the card with the settings of a channel.
const EDITOR: f32 = 270.0;

pub fn cut(ui: &Ui, text: String, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    // egui remembers this one, no matter how the space for it changes.
    let whole = ui.painter().layout_no_wrap(text.clone(), font.clone(), color);
    if whole.size().x <= width.max(10.0) && whole.rows.len() == 1 {
        return whole;
    }
    let mut job = egui::text::LayoutJob::simple_singleline(text, font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    ui.painter().layout_job(job)
}

/// Like `cut`, but keeps the end, too. Names of files often differ only there, such as in their date.
pub fn cut_middle(ui: &Ui, text: String, font: FontId, color: Color32, width: f32) -> Arc<Galley> {
    let whole = ui.painter().layout_no_wrap(text.clone(), font.clone(), color);
    let widths: Vec<f32> = whole.rows.iter().flat_map(|r| &r.glyphs).map(|g| g.advance_width).collect();
    let count = text.chars().count();
    // Some characters share one glyph.
    if whole.size().x <= width || whole.rows.len() != 1 || widths.len() != count {
        return cut(ui, text, font, color, width);
    }
    let dots = ui.painter().layout_no_wrap("…".to_owned(), font.clone(), color).size().x;
    let (start, end) = ends(&widths, width - dots);
    let short = text.chars().take(start).chain(['…']).chain(text.chars().skip(count - end)).collect();
    cut(ui, short, font, color, width)
}

/// How many characters at the start and at the end fit, with half of the room for each.
fn ends(widths: &[f32], room: f32) -> (usize, usize) {
    fn fitting<'a>(widths: impl Iterator<Item = &'a f32>, mut room: f32) -> usize {
        let fits = |w: &&f32| {
            room -= **w;
            room >= 0.0
        };
        widths.take_while(fits).count()
    }
    (fitting(widths.iter(), room / 2.0), fitting(widths.iter().rev(), room / 2.0))
}

/// Channels with a line on that axis, also hidden ones and those with an error.
fn lines_on(doc: &Doc, p: usize, side: Side) -> Vec<usize> {
    let on = |c: &Channel| c.on(p) && c.side == side && c.style.on_axis();
    (0..doc.channels.len()).filter(|i| on(&doc.channels[*i])).collect()
}

/// `fresh` is a formula that waits for its text, which is no error yet.
fn swatch(ui: &Ui, theme: &Theme, c: &Channel, at: Pos2, size: f32, fresh: bool) {
    let r = Rect::from_center_size(at, vec2(size, size));
    if c.error().is_some() && !fresh {
        ui.painter().text(at, Align2::CENTER_CENTER, "!", semibold(13.0), theme.error());
    } else if c.visible {
        ui.painter().rect_filled(r, size / 3.0, theme.ink(c.ink));
    } else {
        ui.painter().rect_stroke(r, size / 3.0, Stroke::new(1.2, theme.surface2), StrokeKind::Inside);
    }
}

/// After a click on a swatch.
fn toggle(doc: &mut Doc, ui: &Ui, i: usize) {
    if ui.input(|input| input.modifiers.alt) { doc.show_only(i) } else { doc.toggle(i) }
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
    let sense = if st.names.touch { Sense::click() } else { Sense::click_and_drag() };
    let r = ui.interact(name, id, sense).on_hover_cursor(CursorIcon::PointingHand);
    r.dnd_set_drag_payload(i);
    let mut hovered = r.hovered();
    let clicked = r.clicked();
    if let Some(at) = swatch {
        let size = if st.names.touch { vec2(26.0, name.height()) } else { vec2(18.0, 18.0) };
        let r = ui.interact(Rect::from_center_size(at, size), id.with("swatch"), Sense::click());
        let r = r.on_hover_cursor(CursorIcon::PointingHand);
        hovered |= r.hovered();
        if r.clicked() {
            toggle(doc, ui, i);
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
        r.on_hover_ui(|ui| {
            ui.label(match &doc.channels[i].source {
                Source::Column(n) => doc.columns[*n].clone(),
                Source::Formula(f) => format!("= {f}"),
            });
            let unset = doc.channels[i].unset_bits();
            if !unset.is_empty() {
                ui.label(format!("Never set: {}", unset.join(", ")));
            }
        });
    }
    hovered
}

// ---------------------------------------------------------------- the column

/// One plot's part of the column: lines from the top, lanes next to their lane.
/// `rest` is the row to show while the pointer is elsewhere.
#[allow(clippy::too_many_arguments)]
pub fn track(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &mut Ui,
    theme: &Theme,
    p: usize,
    r: &PlotRects,
    x: Rangef,
    rest: Option<usize>,
) {
    let on_lane = |i: usize| r.lanes.iter().any(|l| l.0 == i);
    let list: Vec<usize> = (0..doc.channels.len()).filter(|i| doc.channels[*i].on(p) && !on_lane(*i)).collect();
    let space = Rect::from_x_y_ranges(x, r.area.top() - 2.0..=r.lines.bottom().max(r.area.top() - 2.0));
    if !list.is_empty() && space.height() > 12.0 {
        // Rows move closer before they need to scroll.
        let (low, high) = if st.names.touch { (26.0, 32.0) } else { (18.0, ROW) };
        let height = (space.height() / list.len() as f32).clamp(low, high);
        ui.scope_builder(UiBuilder::new().max_rect(space).id_salt(("track", p)), |ui| {
            let scroll = egui::ScrollArea::vertical().auto_shrink(false).min_scrolled_height(0.0);
            scroll.show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for i in list {
                    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
                    if ui.is_rect_visible(row) {
                        track_row(doc, st, ui, theme, i, None, row, rest);
                    }
                }
            });
        });
    }
    for (i, k, lane) in &r.lanes {
        // Hiding a channel in this frame takes its lanes away.
        let Some(bit) = doc.channels[*i].shown().map(|c| c.lanes[*k].bit) else { continue };
        track_row(doc, st, ui, theme, *i, Some(bit), Rect::from_x_y_ranges(x, lane.y_range()), rest);
    }
}

/// `lane` is set for a row next to a lane and then holds its bit, if it shows one.
#[allow(clippy::too_many_arguments)]
fn track_row(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    theme: &Theme,
    i: usize,
    lane: Option<Option<u8>>,
    row: Rect,
    rest: Option<usize>,
) {
    let painter = ui.painter();
    let dot = pos2(row.left() + 12.0, row.center().y);
    let bit = lane.flatten();
    if react(doc, st, ui, row, Some(dot), ("track", i, bit), i) {
        painter.rect_filled(row, 6.0, theme.edge().gamma_multiply(0.7));
    } else if st.near == Some(i) && bit.is_none() {
        painter.rect_filled(row, 6.0, theme.edge().gamma_multiply(0.4));
    }
    let c = &doc.channels[i];
    let at = st.row.filter(|_| c.shown().is_some());
    let set = bit.zip(at.and_then(|row| c.register(row))).is_some_and(|(b, v)| v >> b & 1 == 1);
    match lane {
        None => swatch(ui, theme, c, dot, 9.0, st.names.fresh == Some(i) && c.is_blank()),
        // Without the pointer on a plot, there is no value to show.
        Some(Some(_)) if !set && at.is_some() => {
            painter.circle_stroke(dot, 2.5, Stroke::new(1.2, theme.surface2));
        }
        Some(_) => {
            painter.circle_filled(dot, 3.0, theme.ink(c.lane_ink(bit)));
        }
    }
    let mut right = row.right() - 8.0;
    let resting = rest.filter(|_| c.shown().is_some() && c.style != Style::Events);
    let value = at.or(resting).and_then(|row| match bit {
        Some(b) => c.bit_state(b, c.register(row)? >> b & 1 == 1).map(str::to_owned),
        None => Some(describe_at(doc, c, Some(row))),
    });
    if let Some(value) = value {
        let color = if at.is_some() { theme.text } else { theme.overlay };
        let g = cut(ui, value, medium(12.5), color, row.width() * 0.5);
        right -= g.size().x;
        painter.galley(pos2(right, row.center().y - g.size().y / 2.0), g, color);
        right -= 8.0;
    }
    let name = bit.map_or_else(|| c.name.clone(), |b| c.bit_name(b));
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

/// Below the rows of the plots: the x axis next to its labels, then more channels.
/// `rest` is the row to show while the pointer is elsewhere.
pub fn foot(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme, r: Rect, rest: Option<usize>) {
    x_row(doc, st, ui, theme, r.with_max_y(r.top() + 20.0), rest);
    ui.scope_builder(UiBuilder::new().max_rect(r.with_min_y(r.top() + 18.0)), |ui| {
        let hidden = doc.channels.iter().filter(|c| !c.visible || doc.is_hidden(c)).count();
        let text = if hidden > 0 { format!("+ {hidden} more") } else { "+ Add".to_owned() };
        menu(doc, st, ui, theme, &text, false);
    });
}

/// The column of the x axis, laid out like a channel. A click opens the choice of another one.
fn x_row(doc: &mut Doc, st: &PlotState, ui: &Ui, theme: &Theme, row: Rect, rest: Option<usize>) {
    let r = ui.interact(row, Id::unique("x axis"), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    let popup = Popup::menu(&r);
    let active = popup.is_open() || r.hovered();
    popup.show(|ui| {
        ui.set_min_width(150.0);
        ui.label(egui::RichText::new("x axis").small().color(theme.overlay));
        egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| x_choices(doc, ui));
    });
    let Some(x) = &doc.x else { return };
    if !Popup::is_id_open(ui.ctx(), Popup::default_response_id(&r)) {
        r.on_hover_text(format!("x axis: {}", x.name));
    }
    let painter = ui.painter();
    let y = row.center().y;
    if active {
        painter.rect_filled(row, 6.0, theme.edge().gamma_multiply(0.7));
    }
    // An arrow along the axis stands where channels have their swatch.
    let (middle, stroke) = (pos2(row.left() + 12.0, y), Stroke::new(1.3, theme.subtext));
    painter.line_segment([middle - vec2(5.5, 0.0), middle + vec2(5.5, 0.0)], stroke);
    for d in [-1.0, 1.0] {
        let tip = middle + vec2(5.5 * d, 0.0);
        painter.add(egui::Shape::line(vec![tip + vec2(-2.8 * d, -2.8), tip, tip + vec2(-2.8 * d, 2.8)], stroke));
    }
    let mut right = row.right() - 8.0;
    if active {
        let tip = pos2(right - 4.0, y + 2.25);
        let ends = vec![tip + vec2(-3.5, -3.5), tip, tip + vec2(3.5, -3.5)];
        painter.add(egui::Shape::line(ends, Stroke::new(1.3, theme.text)));
        right -= 16.0;
    } else if let Some(at) = st.row.or(rest) {
        let mut text = axis::x_value(x.kind, x.values.at(at), x.step, x.decimals);
        if x.kind == XKind::Number && !x.unit.is_empty() {
            text += &format!("\u{a0}{}", x.unit);
        }
        let color = if st.row.is_some() { theme.text } else { theme.overlay };
        let g = cut(ui, text, medium(12.5), color, row.width() * 0.5);
        right -= g.size().x;
        painter.galley(pos2(right, y - g.size().y / 2.0), g, color);
        right -= 8.0;
    }
    // The name is cut before the words that tell what it is.
    let left = row.left() + 25.0;
    let label = cut(ui, "x axis".to_owned(), FontId::proportional(12.0), theme.overlay, 60.0);
    let name = cut(ui, x.name.clone(), FontId::proportional(13.0), theme.text, right - left - label.size().x - 7.0);
    painter.galley(pos2(left + name.size().x + 7.0, y - label.size().y / 2.0 + 0.5), label, theme.overlay);
    painter.galley(pos2(left, y - name.size().y / 2.0), name, theme.text);
}

// ---------------------------------------------------------------- the folded column

/// Height of the row with names and values above a plot.
pub const READOUTS: f32 = 32.0;

/// Space between two readouts, and what has to stay free for the number of those that are missing.
const SPACE: f32 = 28.0;
const SPARE: f32 = 40.0;

/// Which readouts have room, given their widths and the steadiness of their channels. The steadiest go first.
fn fitting(items: &[(f32, u8)], mut room: f32) -> Vec<bool> {
    let mut fits = vec![false; items.len()];
    for level in 0..=2 {
        for (i, (width, _)) in items.iter().enumerate().filter(|(_, item)| item.1 == level) {
            if room >= width + SPARE {
                room -= width + SPACE;
                fits[i] = true;
            }
        }
    }
    fits
}

/// Names and values above the plot. `rest` is the row to show while the pointer is elsewhere.
/// Where there is no room for all, those of channels that hardly change are left out first.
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
    let ends = (r.header.left() + 18.0, r.header.right() - 18.0);
    let mut items = Vec::new();
    // The values get smaller before some are left out.
    for size in [14.0, 12.0] {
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
                let tone = if st.near == Some(i) { theme.text } else { theme.subtext };
                let name = cut(ui, c.name.clone(), medium(12.0), tone, 220.0);
                // Without a row, there is no value to show.
                let text = st.row.or(rest).map_or(String::new(), |row| describe_at(doc, c, Some(row)));
                let split = text.strip_suffix(c.unit.as_str()).and_then(|v| v.strip_suffix('\u{a0}'));
                let (value, unit) = split.map_or((text.as_str(), ""), |v| (v, c.unit.as_str()));
                let value = cut(ui, value.to_owned(), semibold(size), color, 260.0);
                let unit = painter.layout_no_wrap(unit.to_owned(), FontId::proportional(13.0), theme.subtext);
                let width = name.size().x + 22.0 + value.size().x + unit.size().x + 4.0;
                items.push((side, i, width, name, value, unit));
            }
        }
        if items.iter().map(|i| i.2 + SPACE).sum::<f32>() < ends.1 - ends.0 {
            break;
        }
    }
    let widths: Vec<_> = items.iter().map(|item| (item.2, doc.steadiness(item.1))).collect();
    let fits = fitting(&widths, ends.1 - ends.0);
    let missing = fits.iter().filter(|fits| !**fits).count();
    let (mut left, mut right) = ends;
    let top = r.header.top() + 9.0;
    for ((side, i, width, name, value, unit), _) in items.into_iter().zip(fits).filter(|(_, fits)| *fits) {
        let x = if side == Side::Right { right - width } else { left };
        match side {
            Side::Right => right -= width + SPACE,
            Side::Left => left += width + SPACE,
        }
        let at = pos2(x + 4.0, top + name.size().y / 2.0);
        let rect = Rect::from_min_size(pos2(x, top), vec2(width, r.header.height() - 14.0));
        react(doc, st, ui, rect, Some(at), ("readout", i), i);
        let fresh = st.names.fresh == Some(i) && doc.channels[i].is_blank();
        swatch(ui, theme, &doc.channels[i], at, 8.0, fresh);
        let line = |g: &Galley| g.rows.first().map_or(0.0, |r| r.pos.y + r.glyphs.first().map_or(0.0, |g| g.pos.y));
        let (name_width, name_line) = (name.size().x, line(&name));
        painter.galley(pos2(x + 14.0, top), name, theme.subtext);
        // All three stand on one line.
        let (x, base) = (x + name_width + 22.0, top + name_line);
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

// ---------------------------------------------------------------- the legend

/// Room that a value of a line needs, whichever it is.
pub fn value_width(doc: &Doc, ui: &Ui, c: &Channel, font: &FontId) -> f32 {
    let Some(cache) = c.shown().filter(|_| c.style.on_axis()) else { return 0.0 };
    let (lo, hi) = cache.series.range;
    let ends = [lo, hi].into_iter().filter(|v| v.is_finite());
    let width = |v| ui.painter().layout_no_wrap(describe(doc, c, v), font.clone(), Color32::WHITE).size().x;
    ends.map(width).fold(0.0, f32::max)
}

pub struct Values {
    /// Whether they stand next to the names.
    pub shown: bool,
    /// The row to show while the pointer is elsewhere.
    pub rest: Option<usize>,
}

/// Names in the upper corners of the plot, on the side of their axis. A picture leaves out what is hidden, and so does a
/// plot without the room for it.
#[allow(clippy::too_many_arguments)]
pub fn legend(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    theme: &Theme,
    p: usize,
    r: &PlotRects,
    values: Values,
    picture: bool,
) {
    const VALUE: f32 = 160.0;
    let row_height = if st.names.touch { 26.0 } else { 19.0 };
    let room = ((r.lines.height() - 24.0) / row_height) as usize;
    if room == 0 {
        return;
    }
    let painter = ui.painter().clone();
    let font = medium(12.0);
    let color = if st.row.is_some() { theme.text } else { theme.overlay };
    let row = st.row.or(values.rest).filter(|_| values.shown);
    let list = |side: Side, row: Option<usize>| {
        let mut members = lines_on(doc, p, side);
        if picture || members.len() > room {
            members.retain(|i| doc.channels[*i].visible);
        }
        let missing = if members.len() > room { members.len() + 1 - room } else { 0 };
        members.truncate(members.len() - missing);
        let (mut widest, mut value_room) = (40.0f32, 0.0f32);
        let mut texts = Vec::new();
        for i in members {
            let c = &doc.channels[i];
            let ink = if !c.visible { theme.overlay } else { theme.text };
            let name = cut(ui, c.name.clone(), FontId::proportional(12.0), ink, r.lines.width() * 0.25);
            let row = row.filter(|_| c.shown().is_some());
            let value = row.map(|row| cut(ui, describe_at(doc, c, Some(row)), font.clone(), color, VALUE));
            if let Some(value) = &value {
                value_room = value_room.max(value.size().x + 14.0);
                value_room = value_room.max(value_width(doc, ui, c, &font).min(VALUE) + 14.0);
            }
            widest = widest.max(name.size().x);
            texts.push((i, name, ink, value));
        }
        let lines = texts.len() + missing.min(1);
        let size = vec2((widest + value_room + 36.0).ceil(), row_height * lines as f32 + 8.0);
        (texts, missing, size)
    };
    let sides = [Side::Left, Side::Right];
    let mut cards = sides.map(|side| list(side, row));
    let taken: f32 = cards.iter().filter(|c| !c.0.is_empty()).map(|c| c.2.x + 8.0).sum();
    if taken + 8.0 > r.lines.width() {
        // The names alone always fit next to each other.
        cards = sides.map(|side| list(side, None));
    }
    for (side, (texts, missing, size)) in sides.into_iter().zip(cards).filter(|(_, c)| !c.0.is_empty()) {
        let left = match side {
            Side::Left => r.lines.left() + 8.0,
            Side::Right => r.lines.right() - 8.0 - size.x,
        };
        let card = Rect::from_min_size(pos2(left, r.lines.top() + 8.0), size);
        // The lines still shimmer through.
        painter.rect(card, 7.0, theme.plot().gamma_multiply(0.88), Stroke::new(1.0, theme.edge()), StrokeKind::Inside);
        let line = |n: usize| {
            let at = card.min + vec2(4.0, 4.0 + row_height * n as f32);
            Rect::from_min_size(at, vec2(size.x - 8.0, row_height))
        };
        let end = line(texts.len()).left_center() + vec2(20.0, 0.0);
        for (n, (i, name, ink, value)) in texts.into_iter().enumerate() {
            let row = line(n);
            let at = pos2(row.left() + 9.0, row.center().y);
            if react(doc, st, ui, row, Some(at), ("legend", i), i) || st.near == Some(i) {
                painter.rect_filled(row, 5.0, theme.edge().gamma_multiply(0.7));
            }
            let c = &doc.channels[i];
            swatch(ui, theme, c, at, 8.0, st.names.fresh == Some(i) && c.is_blank());
            painter.galley(pos2(row.left() + 20.0, at.y - name.size().y / 2.0), name, ink);
            if let Some(value) = value {
                painter.galley(pos2(row.right() - 7.0 - value.size().x, at.y - value.size().y / 2.0), value, color);
            }
        }
        if missing > 0 {
            let text = format!("+ {missing} more");
            painter.text(end, Align2::LEFT_CENTER, text, FontId::proportional(12.0), theme.overlay);
        }
    }
}

// ---------------------------------------------------------------- the same on a narrow screen

/// A line with the names and values of two channels, and how many of them there can be above a plot.
const LINE: f32 = 27.0;
const LINES: usize = 4;

fn grid_lines(channels: usize) -> usize {
    channels.div_ceil(2).min(LINES)
}

/// Height of what `grid` paints above a plot.
pub fn grid_height(doc: &Doc, p: usize) -> f32 {
    let on = |c: &&Channel| c.on(p) && c.visible && c.style.on_axis();
    grid_lines(doc.channels.iter().filter(on).count()) as f32 * LINE + 10.0
}

/// Names and values above the plot, two in a line. The values stay in their places when they change.
/// `rest` is the row to show without a cursor.
pub fn grid(doc: &mut Doc, st: &mut PlotState, ui: &Ui, theme: &Theme, p: usize, r: &PlotRects, rest: Option<usize>) {
    const BETWEEN: f32 = 18.0;
    let mut list = [Side::Left, Side::Right].map(|side| lines_on(doc, p, side)).concat();
    list.retain(|i| doc.channels[*i].visible);
    let painter = ui.painter().clone();
    let cells = 2 * grid_lines(list.len());
    let missing = if list.len() > cells { list.len() + 1 - cells } else { 0 };
    let width = (r.header.width() - 24.0 - BETWEEN) / 2.0;
    let cell = |n: usize| {
        let at = vec2(12.0 + (n % 2) as f32 * (width + BETWEEN), 6.0 + (n / 2) as f32 * LINE);
        Rect::from_min_size(r.header.min + at, vec2(width, LINE))
    };
    list.truncate(cells - missing.min(1));
    for (n, i) in list.iter().copied().enumerate() {
        let cell = cell(n);
        // Without a swatch to tap, since a channel that is hidden by accident would be gone from here.
        if react(doc, st, ui, cell, None, ("cell", i), i) {
            painter.rect_filled(cell.expand2(vec2(5.0, 0.0)), 6.0, theme.edge().gamma_multiply(0.7));
        }
        let c = &doc.channels[i];
        swatch(ui, theme, c, pos2(cell.left() + 5.0, cell.center().y), 9.0, st.names.fresh == Some(i) && c.is_blank());
        let color = if st.row.is_some() { theme.text } else { theme.overlay };
        let value = st.row.or(rest).map_or(String::new(), |row| describe_at(doc, c, Some(row)));
        let value = cut(ui, value, semibold(13.0), color, width * 0.62);
        let left = cell.left() + 16.0;
        let name = cut(ui, c.name.clone(), medium(12.5), theme.subtext, cell.right() - left - value.size().x - 6.0);
        painter.galley(pos2(left, cell.center().y - name.size().y / 2.0), name, theme.subtext);
        let at = pos2(cell.right() - value.size().x, cell.center().y - value.size().y / 2.0);
        painter.galley(at, value, color);
    }
    if missing > 0 {
        let at = cell(cells - 1).left_center();
        painter.text(at, Align2::LEFT_CENTER, format!("+ {missing} more"), medium(12.5), theme.overlay);
    }
}

/// The names of the lanes, each in the space above its lane, with what it shows at the cursor at the other end.
pub fn captions(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    theme: &Theme,
    r: &PlotRects,
    height: f32,
    rest: Option<usize>,
) {
    for (i, k, lane) in &r.lanes {
        let Some(bit) = doc.channels[*i].shown().map(|c| c.lanes[*k].bit) else { continue };
        // The dot of the row stands at the left end of the lane.
        let row = Rect::from_x_y_ranges(lane.x_range().expand(8.0), lane.top() - height..=lane.top());
        // The lines of events would cross the text.
        ui.painter().rect_filled(row, 0.0, theme.plot());
        track_row(doc, st, ui, theme, *i, Some(bit), row, rest);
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
        let filter = TextEdit::singleline(&mut st.names.filter)
            .align(egui::Align2::LEFT_CENTER)
            .hint_text("Filter channels")
            .margin(vec2(8.0, 4.0));
        ui.spacing_mut().button_padding = vec2(8.0, 3.0);
        let filter = ui.add(filter.desired_width(f32::INFINITY));
        // On a phone, the keyboard would cover half of the list.
        if button.clicked() && !st.names.touch {
            filter.request_focus();
        }
        let needle = st.names.filter.to_lowercase();
        let hit = |c: &Channel| {
            let column = if let Source::Column(n) = c.source { doc.columns[n].as_str() } else { "" };
            (all || !c.visible || doc.is_hidden(c))
                && (c.name.to_lowercase().contains(&needle) || column.to_lowercase().contains(&needle))
        };
        let mut found: Vec<usize> = (0..doc.channels.len()).filter(|i| hit(&doc.channels[*i])).collect();
        found.sort_by_key(|i| doc.channels[*i].plot.unwrap_or(usize::MAX));
        // The rest of the menu has to fit as well.
        let room = (ui.ctx().content_rect().height() - 260.0).clamp(90.0, 380.0);
        egui::ScrollArea::vertical().max_height(room).show(ui, |ui| {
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
                let height = if st.names.touch { 38.0 } else { ROW };
                let (row, r) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
                let r = r.on_hover_cursor(CursorIcon::PointingHand);
                let pen = Rect::from_min_max(pos2(row.right() - 40.0, row.top()), row.max);
                let c = &doc.channels[i];
                let seen = c.visible && !doc.is_hidden(c);
                let pointed = r.contains_pointer();
                if pointed {
                    ui.painter().rect_filled(row, 5.0, theme.surface0);
                }
                // A finger does not point at a row before it taps.
                if seen && (pointed || st.names.touch) {
                    let e = ui.interact(pen, r.id.with("edit"), Sense::click());
                    let e = e.on_hover_cursor(CursorIcon::PointingHand);
                    let color = if e.hovered() { theme.accent() } else { theme.subtext };
                    ui.painter().text(pen.center(), Align2::CENTER_CENTER, "Edit", FontId::proportional(12.0), color);
                    if e.clicked() {
                        edit = Some(i);
                    }
                    if pointed {
                        st.focus = Some(i);
                    }
                }
                swatch(ui, theme, c, pos2(row.left() + 13.0, row.center().y), 9.0, false);
                let color = if seen { theme.text } else { theme.subtext };
                let g = cut(ui, c.name.clone(), FontId::proportional(13.0), color, row.width() - 72.0);
                ui.painter().galley(pos2(row.left() + 26.0, row.center().y - g.size().y / 2.0), g, color);
                if r.clicked() {
                    toggle(doc, ui, i);
                }
            }
        });
        ui.separator();
        let any = doc.channels.iter().any(|c| c.visible);
        if ui.add_enabled(any, egui::Button::new("Hide all channels")).clicked() {
            doc.hide_all();
        }
        if ui.button("New formula …").on_hover_text("Add a channel computed from others").clicked() {
            edit = Some(doc.add_computed());
            (st.names.typing, st.names.fresh) = (true, edit);
            doc.refresh();
        }
        if all {
            let name = doc.x.as_ref().map_or("choose …", |x| x.name.as_str());
            let text = format!("x axis: {name}");
            crate::theme::menu(ui, text, |ui| {
                let room = (ui.ctx().content_rect().height() - 40.0).min(380.0);
                egui::ScrollArea::vertical().max_height(room).show(ui, |ui| x_choices(doc, ui));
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

/// Fills the window until an x axis is chosen.
pub fn choose_x(doc: &mut Doc, ui: &mut Ui, theme: &Theme) {
    let mut pick = None;
    ui.vertical_centered(|ui| {
        ui.add_space((ui.available_height() * 0.12).min(90.0));
        ui.heading("Which column is the x axis?");
        ui.label("No column holds a time or rises in even steps.");
        ui.add_space(14.0);
        let width = ui.available_width().min(456.0) - 16.0;
        let height = if ui.spacing().interact_size.y > 32.0 { 44.0 } else { 32.0 };
        ui.allocate_ui(vec2(width, ui.available_height() - 20.0), |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                for (s, name, note) in doc.x_candidates() {
                    let (r, response) = ui.allocate_exact_size(vec2(width, height), Sense::click());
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
pub fn editor(doc: &mut Doc, st: &mut State, ui: &Ui, theme: &Theme) {
    let ctx = ui.ctx();
    // A tap on another name moves the editor there at once.
    drop_blank(doc, st);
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
    let frame = egui::Frame::window(&ctx.global_style()).inner_margin(12.0);
    let area = egui::Area::new(Id::unique("editor")).order(egui::Order::Middle).fixed_pos(at).constrain(true);
    let r = area.show(ctx, |ui| {
        frame.show(ui, |ui| {
            ui.set_width(EDITOR);
            // Fields need to be told apart from the card.
            ui.visuals_mut().text_edit_bg_color = Some(theme.window());
            ui.visuals_mut().widgets.inactive.weak_bg_fill = theme.window();
            ui.visuals_mut().widgets.inactive.bg_fill = theme.window();
            if st.touch {
                let room = ctx.content_rect().height() - 40.0;
                egui::ScrollArea::vertical().max_height(room).show(ui, |ui| inspector(doc, st, i, ui, theme));
            } else {
                inspector(doc, st, i, ui, theme);
            }
        });
    });
    let outside = ctx.input(|i| i.pointer.interact_pos()).is_some_and(|p| !r.response.rect.contains(p));
    // A list opened from the editor reaches beyond it.
    if !popup && ((pressed && outside) || ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape))) {
        st.edited = None;
        st.dismissed = pressed.then_some(i);
    }
    drop_blank(doc, st);
}

/// Deletes a new formula that the editor has left without a text.
fn drop_blank(doc: &mut Doc, st: &mut State) {
    let edited = st.edited.map(|e| e.0);
    let Some(i) = st.fresh.filter(|i| edited != Some(*i)) else { return };
    st.fresh = None;
    if doc.channels.get(i).is_some_and(Channel::is_blank) {
        doc.delete(i);
        if let Some(e) = st.edited.as_mut().filter(|e| e.0 > i) {
            e.0 -= 1;
        }
    }
}

fn inspector(doc: &mut Doc, st: &mut State, i: usize, ui: &mut Ui, theme: &Theme) {
    let mut recompute = false;
    let mut redraw = false;
    let mut move_to = None;
    let mut delete = false;
    let mut remove = false;
    let mut duplicate = false;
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
        let r = ui.add(edit);
        if std::mem::take(&mut st.typing) {
            r.request_focus();
        }
        recompute |= r.on_hover_text(expr::HELP).changed();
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
        let waiting = st.fresh == Some(i) && doc.channels[i].is_blank();
        if let Some(e) = doc.channels[i].error().filter(|_| !waiting) {
            ui.colored_label(theme.error(), e);
        }
    }

    let c = &mut doc.channels[i];
    const FIELD: f32 = 78.0;
    egui::Grid::new("fields").num_columns(4).spacing(vec2(10.0, 6.0)).show(ui, |ui| {
        ui.label("Style");
        let current = Style::ALL.iter().find(|s| s.0 == c.style).map_or("", |s| s.1);
        egui::ComboBox::from_id_salt("style").selected_text(current).width(FIELD).show_ui(ui, |ui| {
            for (s, name) in Style::ALL {
                recompute |= ui.selectable_value(&mut c.style, s, name).changed();
            }
        });
        ui.label("Unit");
        redraw |= ui.add(TextEdit::singleline(&mut c.unit).desired_width(FIELD)).changed();
        ui.end_row();

        ui.label("Plot");
        let current = c.plot.map_or("–".to_owned(), |p| (p + 1).to_string());
        egui::ComboBox::from_id_salt("plot").selected_text(current).width(FIELD).show_ui(ui, |ui| {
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

        // Texts for codes; on a line they would only be noise.
        if !lookups.is_empty() && (!c.style.on_axis() || c.lookup.is_some()) {
            ui.label("Lookup");
            let current = c.lookup.clone().unwrap_or_else(|| "None".into());
            egui::ComboBox::from_id_salt("lookup").selected_text(current).width(FIELD).truncate().show_ui(ui, |ui| {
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
            let line = |(b, d): (&u8, &BitDetails)| format!("{b} {}", d.name.as_ref().map_or("", Text::get));
            let lines = c.bits.iter().map(line).collect::<Vec<_>>();
            st.bits = (Some(i), lines.join("\n"));
        }
        let edit = TextEdit::multiline(&mut st.bits.1).desired_rows(3).desired_width(f32::INFINITY);
        let hint = "One bit per line, e.g.\n0 Pump on\n3 Fault";
        if ui.add(edit.hint_text(hint)).changed() {
            let parse = |l: &str| {
                let (bit, name) = l.trim().split_once(' ').unwrap_or((l.trim(), ""));
                Some((bit.trim_end_matches([':', '=']).parse().ok().filter(|b| *b < 64)?, name.trim().to_owned()))
            };
            // The rest of what the config says about a bit stays.
            let details = |(bit, name): (u8, String)| {
                let old = c.bits.get(&bit).cloned().unwrap_or_default();
                let same = old.name.clone().filter(|t| t.get() == name);
                (bit, BitDetails { name: same.or((!name.is_empty()).then(|| name.as_str().into())), ..old })
            };
            c.bits = st.bits.1.lines().filter_map(parse).map(details).collect();
            recompute = true;
        }
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let c = &doc.channels[i];
        let copied = || doc.channels.iter().filter(|o| o.source == c.source).count() > 1;
        if matches!(c.source, Source::Formula(_)) || copied() {
            delete = ui.button("Delete").clicked();
        } else {
            remove = ui.button("Remove from plot").clicked();
        }
        duplicate = ui.button("Duplicate").on_hover_text("Shows it in another plot, too").clicked();
    });

    if remove {
        (doc.channels[i].plot, doc.channels[i].visible) = (None, false);
        st.edited = None;
        doc.prune();
        doc.refresh();
    } else if duplicate {
        let copy = doc.duplicate(i);
        st.edited = st.edited.map(|(_, at)| (copy, at));
        (st.bits.0, st.uses) = (None, None);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_ends_of_a_long_name_stay() {
        assert_eq!(ends(&[10.0; 20], 100.0), (5, 5));
        assert_eq!(ends(&[10.0; 20], 99.0), (4, 4));
        // Wide characters take the room of several others.
        assert_eq!(ends(&[30.0, 30.0, 10.0, 10.0, 10.0, 10.0, 10.0], 80.0), (1, 4));
        assert_eq!(ends(&[10.0; 20], -5.0), (0, 0));
        assert_eq!(ends(&[], 100.0), (0, 0));
    }

    #[test]
    fn readouts_of_steady_channels_are_left_out_first() {
        let fits = |steady: [u8; 5], room: f32| fitting(&steady.map(|s| (100.0, s)), room);
        let quiet = [2, 0, 1, 0, 0];
        assert_eq!(fits(quiet, 1000.0), [true; 5]);
        assert_eq!(fits(quiet, 550.0), [false, true, true, true, true]);
        assert_eq!(fits(quiet, 400.0), [false, true, false, true, true]);
        assert_eq!(fits(quiet, 300.0), [false, true, false, true, false]);
        // Otherwise the position counts.
        assert_eq!(fits([0; 5], 300.0), [true, true, false, false, false]);
        assert_eq!(fits([2; 5], 300.0), [true, true, false, false, false]);
        // One that is too wide does not keep the next one out.
        assert_eq!(fitting(&[(500.0, 0), (100.0, 1)], 300.0), [false, true]);
    }
}
