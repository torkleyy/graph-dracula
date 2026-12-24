//! The stacked plots: layout, pan and zoom, painting and the cursor readout.

use crate::{
    axis,
    config::{Side, Style},
    doc::{Channel, Doc, Range, XAxis},
    draw::{self, Span, XMap},
    events,
    gpu::{Block, Gpu, Line, Scene},
    limits, names,
    theme::{Theme, medium},
};
use eframe::{
    egui::{
        self, Align2, Color32, CursorIcon, FontId, Id, Pos2, Rect, Response, Sense, Stroke, StrokeKind, Ui, pos2, vec2,
    },
    egui_glow,
};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    ops::RangeInclusive,
    sync::{Arc, Mutex},
};

const FONT: f32 = 11.5;
/// Space around everything.
const PAD: f32 = 10.0;
/// The y axes. Long labels and the names of lanes widen them.
const Y_AXIS: f32 = 48.0;
const X_AXIS: f32 = 44.0;
/// From the last plot down to the labels of the x axis.
const X_LABEL: f32 = 7.0;
/// Above each plot, and below it.
const HEADER: f32 = 12.0;
const GAP: f32 = 12.0;
const LANE: f32 = 21.0;
const HALF_WIDTH: f32 = 1.1;
/// Room for the names of events above the plots.
const STRIP: f32 = 21.0;
/// The longest name of a lane left of the plots.
const LANE_NAME: f32 = 110.0;
/// Right of the plots if there is no right axis.
const MARGIN: f32 = 16.0;
/// On curves, a box thinner than this only selects a range of the longer side.
const THIN: f32 = 12.0;
/// The lines of a plot cannot be made lower by hand.
const LOWEST: f32 = 24.0;
/// Seconds that a jump to another view takes.
const GLIDE: f64 = 0.18;

/// What the pointer acts on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Target {
    Plot(usize),
    Y(usize, Side),
    X,
}

/// What a drag in a plot selects. It is settled when the drag starts, so that a pointer that drifts changes nothing.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Selects {
    XRange,
    Box,
    /// A box, or a range if it is flat or narrow.
    Any,
}

#[derive(Clone, Copy)]
struct ZoomBox {
    target: Target,
    from: Pos2,
    selects: Selects,
}

/// Per-document view state that is not worth saving.
#[derive(Default)]
pub struct PlotState {
    zoom_box: Option<ZoomBox>,
    /// Row under the cursor; its values stand next to the names.
    pub row: Option<usize>,
    /// Channel to emphasise in the next frame, set while hovering its name.
    pub focus: Option<usize>,
    /// The channel whose line or lane is under the pointer.
    pub near: Option<usize>,
    /// The view from before a jump that happened in this frame.
    jump: Option<View>,
    glide: Option<Glide>,
    /// Scrolling that began before a jump still trickles in and must not move the new view.
    muted: bool,
    /// Width of the widest label of the left and the right axes in the last frame.
    ticks: [f32; 2],
    pub names: names::State,
    pub events: events::State,
    /// A part of the x axis to point out in the next frame, set while hovering an event.
    pub mark: Option<Range>,
    /// Where the lanes have a text that is not cut: the plot, the number of the lane and the part of it, in points.
    texts: Vec<(usize, usize, RangeInclusive<f32>)>,
    scenes: HashMap<usize, Arc<Scene>>,
}

/// The ranges of x and of the y axes of every plot.
#[derive(Clone, PartialEq)]
struct View {
    x: Range,
    y: Vec<[Range; 2]>,
}

impl View {
    fn of(doc: &Doc) -> Self {
        Self { x: doc.view, y: doc.plots.iter().map(|p| [p.axes[0].view, p.axes[1].view]).collect() }
    }
}

impl PlotState {
    /// To be called before a jump.
    pub fn jump_from(&mut self, doc: &mut Doc) {
        self.land(doc);
        self.jump = Some(View::of(doc));
    }

    /// Finishes an animation at once, before something else moves the view.
    pub fn land(&mut self, doc: &mut Doc) {
        let Some(g) = self.glide.take() else { return };
        doc.view = g.to.x;
        for (plot, to) in doc.plots.iter_mut().zip(&g.to.y) {
            plot.axes.iter_mut().zip(to).filter(|(a, _)| a.manual).for_each(|(a, to)| a.view = *to);
        }
    }
}

/// A short animation after a jump, so that one sees where the new view lies in the old one.
struct Glide {
    start: f64,
    from: View,
    to: View,
    /// As set in the last frame. If the document differs, it got a new view or other plots since.
    last: View,
}

pub struct Env<'a> {
    pub theme: &'a Theme,
    pub gpu: &'a Arc<Mutex<Gpu>>,
    pub fit_y: bool,
    /// The names stand above the plots instead of in a column.
    pub folded: bool,
    /// For a picture: without the pointer's traces and the buttons.
    pub clean: bool,
    /// Distinguishes the textures of several open files.
    pub doc_id: u64,
}

pub struct PlotRects {
    /// The index of the plot. Hidden ones have no rects.
    pub plot: usize,
    pub header: Rect,
    /// Lines and lanes together.
    pub area: Rect,
    /// Lines only.
    pub lines: Rect,
    /// Channel, number of its lane, and where that is.
    pub lanes: Vec<(usize, usize, Rect)>,
}

fn rects_of(rects: &[PlotRects], plot: usize) -> &PlotRects {
    rects.iter().find(|r| r.plot == plot).expect("a plot that is shown")
}

fn unlerp(r: Range, v: f64) -> f64 {
    (v - r.0) / (r.1 - r.0)
}

fn lerp(r: Range, t: f64) -> f64 {
    r.0 + (r.1 - r.0) * t
}

fn zoom(r: Range, at: f64, factor: f64) -> Range {
    let a = lerp(r, at);
    (a - (a - r.0) * factor, a + (r.1 - a) * factor)
}

fn fill(c: Color32, alpha: f32) -> [f32; 4] {
    let [r, g, b, _] = c.to_array();
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, alpha]
}

/// A value as shown in the readout and next to the names.
pub fn describe(doc: &Doc, c: &Channel, v: f64) -> String {
    if v.is_nan() {
        return "–".into();
    }
    if let Some(label) = doc.label(c, v) {
        return if doc.is_text(c) { label.to_owned() } else { format!("{v} · {label}") };
    }
    let range = c.shown().map_or(1.0, |s| s.series.range.1 - s.series.range.0);
    let mut s = axis::value(v, c.decimals, doc.file_decimals(c), range);
    if !c.unit.is_empty() {
        s.push('\u{a0}');
        s += &c.unit;
    }
    s
}

/// What to show for a channel at a row, or without one.
pub fn describe_at(doc: &Doc, c: &Channel, row: Option<usize>) -> String {
    match row.and_then(|row| c.register(row)) {
        Some(bits) if c.style == Style::Bits => format!("0x{bits:X}"),
        _ => describe(doc, c, row.map_or(f64::NAN, |row| c.at(row))),
    }
}

/// The view after the pointer or keyboard asked for `want`, kept within sane limits.
fn limit_x(doc: &Doc, want: Range) -> Range {
    let full = doc.full_view();
    let size = full.1 - full.0;
    let tiny = doc.x.as_ref().map_or(1e-9, |x| x.step * 1e-3).max(full.0.abs().max(full.1.abs()) * 1e-13);
    let span = want.1 - want.0;
    if !span.is_finite() || span < tiny || span > size * 20.0 {
        return doc.view;
    }
    // Always keep a bit of data in reach.
    let shift = (full.0 - want.1 + span * 0.05).max(0.0) + (full.1 - want.0 - span * 0.05).min(0.0);
    (want.0 + shift, want.1 + shift)
}

/// Brings a part of the x axis into view, with some of what is around it.
pub fn go_to(doc: &mut Doc, st: &mut PlotState, part: Range) {
    let Some(x) = &doc.x else { return };
    let around = ((part.1 - part.0) * 1.5).max(x.step * 60.0);
    look_at(doc, st, (part.0 - around, part.1 + around));
}

pub fn look_at(doc: &mut Doc, st: &mut PlotState, view: Range) {
    st.jump_from(doc);
    doc.view = limit_x(doc, limits::ordered(view));
}

pub fn reset(doc: &mut Doc, st: &mut PlotState) {
    st.glide = None;
    st.jump = Some(View::of(doc));
    doc.view = doc.full_view();
    free_y(doc, st);
}

/// Lets all y axes follow the data again.
pub fn free_y(doc: &mut Doc, st: &mut PlotState) {
    st.land(doc);
    st.jump.get_or_insert_with(|| View::of(doc));
    doc.plots.iter_mut().flat_map(|p| &mut p.axes).for_each(|a| a.manual = false);
}

/// Fits the y axes that the user did not move, and plays the animation after a jump.
fn settle_views(doc: &mut Doc, st: &mut PlotState, ui: &Ui, env: &Env) {
    let now = ui.input(|i| i.time);
    if let Some(from) = st.jump.take() {
        let to = View::of(doc);
        st.glide = Some(Glide { start: now, last: from.clone(), from, to });
        st.muted = true;
    } else if let Some(g) = &st.glide {
        if g.last.x != doc.view {
            st.glide = None;
        } else if g.last.y.len() != doc.plots.len() {
            st.land(doc);
        }
    }
    let progress = st.glide.as_ref().map_or(1.0, |g| ((now - g.start) / GLIDE).clamp(0.0, 1.0));
    let eased = 1.0 - (1.0 - progress).powi(3);
    let mix = |a: Range, b: Range| if eased < 1.0 { (lerp((a.0, b.0), eased), lerp((a.1, b.1), eased)) } else { b };
    if let Some(g) = &st.glide {
        doc.view = mix(g.from.x, g.to.x);
    }
    let Some(x) = &doc.x else { return };
    // Fits to where the glide ends, or the scale would move twice.
    let end = st.glide.as_ref().map_or(doc.view, |g| g.to.x);
    let rows = (env.fit_y && x.sorted()).then(|| draw::rows_in(&x.values, end));
    for p in 0..doc.plots.len() {
        for side in [Side::Left, Side::Right] {
            let k = side as usize;
            let glide = st.glide.as_ref().and_then(|g| Some((g.from.y.get(p)?[k], g.to.y.get(p)?[k])));
            let axis = &doc.plots[p].axes[k];
            let target = match glide {
                Some((_, to)) if axis.manual => to,
                None if axis.manual => axis.view,
                _ => doc.fitted(p, side, rows),
            };
            doc.plots[p].axes[k].view = glide.map_or(target, |(from, _)| mix(from, target));
        }
    }
    if progress < 1.0 {
        let last = View::of(doc);
        st.glide.as_mut().unwrap().last = last;
        ui.ctx().request_repaint();
    } else {
        st.glide = None;
    }
}

/// `column` is the width of the names, which can be dragged.
pub fn show(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, env: &Env, column: &mut f32) {
    if env.clean {
        // Nothing reacts to the pointer in this frame.
        st.focus = None;
        ui.visuals_mut().disabled_alpha = 1.0;
        ui.disable();
    }
    let ppp = ui.pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let all = ui.available_rect_before_wrap();
    ui.allocate_rect(all, Sense::hover());
    // Long labels widen the margins, in steps so that the plots stay put while zooming.
    let widen = |margin: f32, label: f32| margin.max(((label + 16.0) / 8.0).ceil() * 8.0);
    let ticks = std::mem::take(&mut st.ticks);
    let (left, right) = (widen(Y_AXIS, ticks[0]), widen(Y_AXIS, ticks[1]));
    let full = Rect::from_min_max(all.min + vec2(PAD, 6.0), all.max - vec2(PAD, PAD));
    let names = if !env.folded { column.clamp(150.0, (all.width() * 0.4).max(150.0)).round() } else { 0.0 };
    st.names.beside = full.left() + names;
    let seen = |c: &Channel| c.shown().is_some() && !doc.is_hidden(c);
    let has_right = doc.channels.iter().any(|c| seen(c) && c.side == Side::Right && c.style.on_axis());
    let has_events = doc.channels.iter().any(|c| c.style == Style::Events && seen(c));
    let left = if env.folded { left.max(lane_names(doc, ui)) } else { left };
    let x0 = snap(full.left() + names + left);
    let x1 = snap(full.right() - if has_right { right } else { MARGIN }).max(x0 + 40.0);
    let strip = if has_events { STRIP } else { 0.0 };
    let panel = full.with_min_x(full.left() + names);
    let rects = arrange(doc, panel, x0, x1, env.folded, strip, snap);
    let x_axis = Rect::from_min_max(pos2(x0, full.bottom() - X_AXIS), pos2(x1, full.bottom()));
    paint_panel(ui, env, &rects, panel, full);

    let hover = interact(doc, st, ui, env.theme, &rects, x_axis).filter(|_| !env.clean);

    let width = ((x1 - x0) * ppp).round() as u32;
    settle_views(doc, st, ui, env);
    let Some(x) = &doc.x else { return };
    let (values, curve) = (x.values.clone(), x.curve.clone());
    let map = XMap::new(&values, doc.view, width, curve.as_deref());

    let cursor = hover.filter(|(t, _)| !matches!(t, Target::Y(..)));
    st.row = cursor.and_then(|(_, pos)| nearest_row(doc, &map, &rects, pos, x0, ppp));
    st.near = cursor.zip(st.row).and_then(|((_, pos), row)| nearest_channel(doc, &rects, pos, row));
    st.texts.clear();
    for r in &rects {
        paint_plot(doc, st, ui, env, r.plot, r, &map, ppp);
    }
    if st.ticks != ticks {
        ui.ctx().request_repaint();
    }
    let focus = st.focus.take();
    // A pill with the time covers labels of the x axis.
    let pill = st.row.zip(doc.x.as_ref()).map(|(row, x)| {
        let half = time_text(ui.painter(), x, map.x[row], Color32::WHITE).size().x / 2.0 + 7.0;
        (x0 + map.px(map.x[row]) as f32 / ppp, half)
    });
    paint_x_axis(doc, ui, env, &rects, x_axis, full, pill);
    paint_events(doc, st, ui, env, &rects, &map, ppp);
    paint_jumps(doc, ui, env, &rects, &map, ppp);
    if let Some(part) = st.mark.take().filter(|_| !env.clean) {
        paint_mark(ui, env, &rects, &map, ppp, part);
    }

    // Names come after the plots, since they react to the pointer first.
    let rest = x_sorted(doc).then(|| map.nearest(map.width)).flatten();
    let resting = rest.filter(|_| !env.clean);
    for r in &rects {
        let p = r.plot;
        if env.folded {
            names::readouts(doc, st, ui, env.theme, p, r, resting);
        } else {
            let x = egui::Rangef::new(full.left(), full.left() + names - 10.0);
            names::track(doc, st, ui, env.theme, p, r, x, resting);
        }
    }
    if !env.folded && !env.clean {
        let foot = Rect::from_min_size(pos2(full.left(), full.bottom() - 40.0), vec2(names - 10.0, 40.0));
        names::foot(doc, st, ui, env.theme, foot, rest);
        let edge = Rect::from_x_y_ranges(full.left() + names - 8.0..=full.left() + names, full.y_range());
        let r = ui.interact(edge, Id::unique("column"), Sense::drag()).on_hover_cursor(CursorIcon::ResizeHorizontal);
        if let Some(at) = r.interact_pointer_pos().filter(|_| r.dragged()) {
            *column = at.x - full.left() + 4.0;
        }
    }
    let mut bands = vec![Rect::NOTHING; doc.plots.len()];
    for r in rects.iter().filter(|r| r.plot < doc.plots.len()) {
        bands[r.plot] = Rect::from_min_max(pos2(full.left(), r.header.top()), pos2(full.right(), r.area.bottom()));
    }
    let below = Rect::from_min_max(pos2(full.left(), full.bottom() - X_AXIS), full.max);
    names::drop_target(doc, ui, env.theme, &bands, below);
    if !env.clean {
        names::editor(doc, &mut st.names, ui, env.theme);
    }
    if st.focus != focus {
        ui.ctx().request_repaint();
    }

    paint_zoom_box(st, ui, env, &rects, x_axis);
    // The names may have changed the channels, and with them the lanes.
    let shown = doc.plots.iter().enumerate().filter(|(_, p)| !p.hidden).map(|(p, _)| p);
    let unchanged = shown.eq(rects.iter().map(|r| r.plot));
    if matches!(hover, Some((Target::Plot(_), _))) && st.zoom_box.is_none() && unchanged {
        paint_cursor(doc, st, ui, env, &rects, &map, ppp);
    }
}

/// Room for the names of lanes left of the plots.
fn lane_names(doc: &Doc, ui: &Ui) -> f32 {
    let mut widest = 0.0f32;
    for c in doc.channels.iter().filter(|c| c.plot.is_some() && c.style != Style::Events) {
        for l in c.shown().iter().flat_map(|s| &s.lanes) {
            let name = l.bit.map_or_else(|| c.name.clone(), |b| c.bit_name(b));
            let text = ui.painter().layout_no_wrap(name, FontId::proportional(FONT), Color32::WHITE);
            widest = widest.max(text.size().x);
        }
    }
    (widest + 20.0).min(LANE_NAME + 20.0)
}

/// What lies below the plots: one panel for all, with lines between them that also part the names.
fn paint_panel(ui: &Ui, env: &Env, rects: &[PlotRects], panel: Rect, full: Rect) {
    let edge = Stroke::new(1.0, env.theme.edge());
    let color = Color32::from_black_alpha(if env.theme.dark { 48 } else { 16 });
    let shadow = egui::epaint::Shadow { offset: [0, 2], blur: 14, spread: 0, color };
    ui.painter().add(shadow.as_shape(panel, 12.0));
    ui.painter().rect(panel, 12.0, env.theme.plot(), edge, StrokeKind::Inside);
    for r in rects.iter().skip(1) {
        ui.painter().hline(full.x_range(), r.header.top().round(), edge);
    }
}

fn x_sorted(doc: &Doc) -> bool {
    doc.x.as_ref().is_some_and(XAxis::sorted)
}

/// `strip` is the room for the names of events, between the first plot and what stands above it.
fn arrange(
    doc: &Doc,
    full: Rect,
    x0: f32,
    x1: f32,
    folded: bool,
    strip: f32,
    snap: impl Fn(f32) -> f32,
) -> Vec<PlotRects> {
    let lanes: Vec<Vec<(usize, usize)>> = (0..doc.plots.len())
        .map(|p| {
            let on = doc.channels.iter().enumerate().filter(|(_, c)| c.on(p) && c.style != Style::Events);
            on.filter_map(|(i, c)| Some((i, c.shown()?.lanes.len())))
                .flat_map(|(i, n)| (0..n).map(move |k| (i, k)))
                .collect()
        })
        .collect();
    let has_lines: Vec<bool> = (0..doc.plots.len())
        .map(|p| {
            lanes[p].is_empty() || doc.channels.iter().any(|c| c.on(p) && c.style.on_axis() && c.shown().is_some())
        })
        .collect();
    let shown: Vec<usize> = (0..doc.plots.len()).filter(|p| !doc.plots[*p].hidden).collect();
    let lane_count: usize = shown.iter().map(|p| lanes[*p].len()).sum();
    let named = |p: usize| doc.channels.iter().any(|c| c.on(p) && c.visible && c.style.on_axis());
    let header = |p: usize| if folded && named(p) { names::READOUTS } else { HEADER };
    let headers: f32 = shown.iter().map(|p| header(*p)).sum();
    let room = full.height() - X_AXIS - strip - headers - GAP * (shown.len() as f32 - 1.0);
    // Many lanes shrink before they squeeze out the lines.
    let lane = LANE.min(room * 0.6 / lane_count.max(1) as f32).max(3.0);
    let weight: f32 = shown.iter().filter(|p| has_lines[**p]).map(|p| doc.plots[*p].height).sum();
    let free = (room - lane * lane_count as f32).max(40.0);
    let mut y = full.top();
    let mut out = Vec::new();
    for p in shown {
        let plot = &doc.plots[p];
        let header = Rect::from_min_max(pos2(full.left(), y), pos2(full.right(), y + header(p)));
        let top = snap(header.bottom() + if out.is_empty() { strip } else { 0.0 });
        let line_bottom = if has_lines[p] { snap(top + free * plot.height / weight.max(0.01)) } else { top };
        let mut lane_top = line_bottom;
        let rows = lanes[p].iter().map(|(i, k)| {
            let r = Rect::from_min_max(pos2(x0, snap(lane_top)), pos2(x1, snap(lane_top + lane)));
            lane_top += lane;
            (*i, *k, r)
        });
        let lanes: Vec<_> = rows.collect();
        let bottom = lanes.last().map_or(line_bottom, |(_, _, r)| r.bottom());
        out.push(PlotRects {
            plot: p,
            header,
            area: Rect::from_min_max(pos2(x0, top), pos2(x1, bottom)),
            lines: Rect::from_min_max(pos2(x0, top), pos2(x1, line_bottom)),
            lanes,
        });
        y = bottom + GAP;
    }
    out
}

// ---------------------------------------------------------------- input

fn interact(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    theme: &Theme,
    rects: &[PlotRects],
    x_axis: Rect,
) -> Option<(Target, Pos2)> {
    let (scrolls, held) = ui.input(|i| {
        let scrolls = i.smooth_scroll_delta() != egui::Vec2::ZERO || i.zoom_delta() != 1.0;
        (scrolls, i.pointer.any_down() || i.pointer.any_released())
    });
    st.muted = st.jump.is_some() || (st.muted && scrolls);
    if !held {
        // The button may have come up while another file was in front.
        st.zoom_box = None;
    }
    let base = Id::unique("plots");
    let mut areas = vec![(Target::X, x_axis)];
    if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        st.zoom_box = None;
    }
    let mut top = rects.first().map_or(0.0, |r| r.header.top());
    for (n, r) in rects.iter().enumerate() {
        let p = r.plot;
        // Neighbours share the gap between them, so that the pointer never falls out of the plots.
        let bottom = rects.get(n + 1).map_or(r.area.bottom(), |n| (r.area.bottom() + n.header.top()) / 2.0);
        areas.push((Target::Plot(p), Rect::from_x_y_ranges(r.area.x_range(), top..=bottom)));
        top = bottom;
        if r.lines.height() > 0.0 {
            let left = Rect::from_min_max(pos2(r.header.left(), r.lines.top()), r.lines.left_bottom());
            let right = Rect::from_min_max(r.lines.right_top(), pos2(r.header.right(), r.lines.bottom()));
            areas.push((Target::Y(p, Side::Left), left));
            if right.width() > 17.0 {
                areas.push((Target::Y(p, Side::Right), right));
            }
        }
    }
    let mut hover = None;
    for (target, rect) in areas {
        let r = ui.interact(rect, base.with(target), Sense::click_and_drag());
        act(doc, st, ui, rects, x_axis, target, &r);
        match target {
            Target::X => limits::x_card(doc, st, theme, &r),
            Target::Y(p, side) => limits::y_card(doc, st, theme, &r, p, side),
            Target::Plot(p) => limits::plot_menu(doc, &r, p),
        }
        if let Some(pos) = r.hover_pos().filter(|p| rect.contains(*p)) {
            hover = Some((target, pos));
        }
        r.on_hover_cursor(match target {
            Target::Plot(_) => CursorIcon::Crosshair,
            Target::X => CursorIcon::ResizeHorizontal,
            Target::Y(..) => CursorIcon::ResizeVertical,
        });
    }
    if resize(doc, ui, theme, rects) {
        st.zoom_box = None;
        return None;
    }
    hover
}

/// Lets the user drag the gap between two plots. Returns whether the pointer is there.
fn resize(doc: &mut Doc, ui: &Ui, theme: &Theme, rects: &[PlotRects]) -> bool {
    let mut busy = false;
    for n in 1..rects.len() {
        // Lanes keep their height, so the lines above and below them change.
        let has_lines = |r: &&PlotRects| r.lines.height() > 0.0;
        let above = rects[..n].iter().rev().find(has_lines);
        let Some((above, below)) = above.zip(rects[n..].iter().find(has_lines)) else { continue };
        let (upper, lower) = (&rects[n - 1], &rects[n]);
        let y = lower.header.top();
        let strip = Rect::from_x_y_ranges(upper.header.x_range(), y - 4.0..=y + 4.0);
        let r = ui.interact(strip, Id::unique(("gap", n)), Sense::click_and_drag());
        let r = r.on_hover_cursor(CursorIcon::ResizeRow);
        busy |= r.hovered() || r.dragged();
        if r.hovered() || r.dragged() {
            ui.painter().hline(strip.x_range(), y.round(), Stroke::new(1.5, theme.accent()));
        }
        let (a, b) = (above.lines.height(), below.lines.height());
        let both = doc.plots[above.plot].height + doc.plots[below.plot].height;
        if r.drag_stopped() || r.double_clicked() {
            // A reload that is under way still has the old heights.
            doc.revision += 1;
        }
        let part = if r.double_clicked() {
            0.5
        } else if r.dragged() && r.drag_delta().y != 0.0 && a + b > 2.0 * LOWEST {
            (a + r.drag_delta().y).clamp(LOWEST, a + b - LOWEST) / (a + b)
        } else {
            continue;
        };
        doc.plots[above.plot].height = both * part;
        doc.plots[below.plot].height = both * (1.0 - part);
    }
    busy
}

fn act(doc: &mut Doc, st: &mut PlotState, ui: &Ui, rects: &[PlotRects], x_axis: Rect, target: Target, r: &Response) {
    let (keys, scroll, pinch) = ui.input(|i| (i.modifiers, i.smooth_scroll_delta(), i.zoom_delta()));
    let moves_x = !matches!(target, Target::Y(..));
    let y_axes: Vec<(usize, Side)> = match target {
        Target::Plot(p) => vec![(p, Side::Left), (p, Side::Right)],
        Target::Y(p, side) => vec![(p, side)],
        Target::X => Vec::new(),
    };
    // Over time, y stays as it is while x moves, or the lines would soon be out of sight. Curves move freely.
    let moves_y = matches!(target, Target::Y(..)) || !x_sorted(doc);

    if r.double_clicked() {
        st.glide = None;
        st.jump = Some(View::of(doc));
        if moves_x {
            doc.view = doc.full_view();
        }
        y_axes.iter().for_each(|(p, s)| doc.plots[*p].axes[*s as usize].manual = false);
        return;
    }

    let boxed = (keys.shift || keys.command) && r.drag_started_by(egui::PointerButton::Primary);
    if boxed || r.drag_started_by(egui::PointerButton::Secondary) {
        let selects = match (x_sorted(doc), keys.command) {
            (false, _) => Selects::Any,
            (true, true) => Selects::Box,
            (true, false) => Selects::XRange,
        };
        st.zoom_box = ui.input(|i| i.pointer.press_origin()).map(|from| ZoomBox { target, from, selects });
    }
    let d = r.drag_delta();
    if r.dragged_by(egui::PointerButton::Primary) && st.zoom_box.is_none() && d != egui::Vec2::ZERO {
        st.land(doc);
        if moves_x && d.x != 0.0 {
            let by = d.x as f64 / x_axis.width() as f64 * (doc.view.1 - doc.view.0);
            doc.view = limit_x(doc, (doc.view.0 - by, doc.view.1 - by));
        }
        if d.y != 0.0 {
            for (p, s) in &y_axes {
                let a = &mut doc.plots[*p].axes[*s as usize];
                // An axis that was zoomed has more to show above and below.
                if moves_y || a.manual {
                    let by = d.y as f64 / rects_of(rects, *p).lines.height().max(1.0) as f64 * (a.view.1 - a.view.0);
                    a.view = (a.view.0 + by, a.view.1 + by);
                    a.manual = true;
                }
            }
        }
    }
    if r.drag_stopped()
        && let Some(zoom_box) = st.zoom_box.filter(|b| b.target == target)
        && let Some(to) = r.interact_pointer_pos().or_else(|| ui.input(|i| i.pointer.latest_pos()))
    {
        st.zoom_box = None;
        let b = Rect::from_two_pos(zoom_box.from, to);
        let (in_x, in_y) = zoom_box.sides(b);
        if in_x || in_y {
            st.land(doc);
            st.jump = Some(View::of(doc));
        }
        if in_x {
            let at = |x: f32| lerp(doc.view, ((x - x_axis.left()) / x_axis.width()).clamp(0.0, 1.0) as f64);
            doc.view = limit_x(doc, (at(b.left()), at(b.right())));
        }
        for (p, s) in y_axes.iter().filter(|_| in_y) {
            let lines = rects_of(rects, *p).lines;
            let a = &mut doc.plots[*p].axes[*s as usize];
            let at = |y: f32| lerp(a.view, ((lines.bottom() - y) / lines.height()).clamp(0.0, 1.0) as f64);
            let (lo, hi) = (at(b.bottom()), at(b.top()));
            if hi > lo {
                a.view = (lo, hi);
                a.manual = true;
            }
        }
    }

    let Some(pos) = r.hover_pos().filter(|p| r.rect.contains(*p)) else { return };
    if st.muted || (scroll == egui::Vec2::ZERO && pinch == 1.0) {
        return;
    }
    st.land(doc);
    let factor = (-scroll.y as f64 * 0.0035).exp() / pinch as f64;
    if factor != 1.0 {
        if moves_x {
            let at = unlerp((x_axis.left() as f64, x_axis.right() as f64), pos.x as f64);
            let end = doc.full_view().1;
            doc.view = if doc.live && x_sorted(doc) && doc.follows() {
                // The latest rows stay in view, or it would no longer go along with them.
                limit_x(doc, (end - (end - doc.view.0) * factor, end + (doc.view.1 - end) * factor))
            } else {
                limit_x(doc, zoom(doc.view, at, factor))
            };
        }
        for (p, s) in y_axes.iter().filter(|_| moves_y) {
            let lines = rects_of(rects, *p).lines;
            let at = ((lines.bottom() - pos.y) / lines.height().max(1.0)).clamp(0.0, 1.0) as f64;
            let a = &mut doc.plots[*p].axes[*s as usize];
            let v = zoom(a.view, at, factor);
            if (1e-12..1e15).contains(&(v.1 - v.0)) {
                a.view = v;
                a.manual = true;
            }
        }
    }
    // With shift held, a mouse wheel scrolls sideways, too.
    if moves_x && scroll.x != 0.0 {
        let by = scroll.x as f64 / x_axis.width() as f64 * (doc.view.1 - doc.view.0);
        doc.view = limit_x(doc, (doc.view.0 - by, doc.view.1 - by));
    }
}

impl ZoomBox {
    /// Whether it zooms x and y once it spans `b`.
    fn sides(self, b: Rect) -> (bool, bool) {
        let (wide, high) = (b.width() > 4.0, b.height() > 4.0);
        match (self.target, self.selects) {
            (Target::X, _) | (Target::Plot(_), Selects::XRange) => (wide, false),
            (Target::Y(..), _) => (false, high),
            (Target::Plot(_), Selects::Box) => (wide && high, wide && high),
            (Target::Plot(_), Selects::Any) => (b.width() >= THIN, b.height() >= THIN),
        }
    }
}

/// The sample next to the pointer. On curves (unsorted x) distance counts in both directions.
fn nearest_row(doc: &Doc, map: &XMap, rects: &[PlotRects], pos: Pos2, x0: f32, ppp: f32) -> Option<usize> {
    let px = ((pos.x - x0) * ppp) as f64;
    let Some(curve) = map.curve else { return map.nearest(px) };
    let r = rects.iter().find(|r| r.lines.contains(pos))?;
    let p = r.plot;
    let mut best = (f64::INFINITY, None);
    for c in doc.channels.iter().filter(|c| c.on(p) && c.style.on_axis()) {
        let Some(cache) = c.shown() else { continue };
        let view = doc.plots[p].axes[c.side as usize].view;
        let scale = r.lines.height() as f64 / (view.1 - view.0);
        let dy = (pos.y - r.lines.top()) as f64;
        let away = |x: f64, y: f64| ((map.px(x) - px) / ppp as f64, (view.1 - y) * scale - dy);
        for ((rows, xs), (_, ys)) in curve.blocks().zip(cache.series.blocks()) {
            // No row of a block is closer than the box around it.
            let ((left, top), (right, bottom)) = (away(xs.0, ys.1), away(xs.1, ys.0));
            if left.max(-right).max(0.0).hypot(top.max(-bottom).max(0.0)) >= best.0 {
                continue;
            }
            for i in rows {
                let (dx, dy) = away(map.x[i], cache.series.values[i]);
                if dx.hypot(dy) < best.0 {
                    best = (dx.hypot(dy), Some(i));
                }
            }
        }
    }
    best.1
}

/// The channel that the pointer is on: a lane, or the closest line.
fn nearest_channel(doc: &Doc, rects: &[PlotRects], pos: Pos2, row: usize) -> Option<usize> {
    let r = rects.iter().find(|r| r.area.contains(pos))?;
    let p = r.plot;
    if let Some((i, ..)) = r.lanes.iter().find(|l| l.2.contains(pos)) {
        return Some(*i);
    }
    let lines = doc.channels.iter().enumerate().filter(|(_, c)| c.on(p) && c.style.on_axis() && c.shown().is_some());
    let distance = |c: &Channel| (line_y(doc, p, r, c, row) - pos.y).abs();
    let close = lines.map(|(i, c)| (distance(c), i)).filter(|(d, _)| *d < 24.0);
    close.min_by(|a, b| a.0.total_cmp(&b.0)).map(|(_, i)| i)
}

/// Where a line is at a row; NaN if there is no value.
fn line_y(doc: &Doc, p: usize, r: &PlotRects, c: &Channel, row: usize) -> f32 {
    let view = doc.plots[p].axes[c.side as usize].view;
    r.lines.bottom() - unlerp(view, c.at(row)) as f32 * r.lines.height()
}

// ---------------------------------------------------------------- painting

fn axis_label(doc: &Doc, p: usize, side: Side) -> String {
    let own = doc.plots[p].axes[side as usize].label.as_ref();
    own.map_or_else(|| axis_units(doc, p, side), |l| l.get().to_owned())
}

pub fn axis_units(doc: &Doc, p: usize, side: Side) -> String {
    let mut units: Vec<&str> = Vec::new();
    for c in doc.channels.iter().filter(|c| c.on(p) && c.side == side && c.style.on_axis() && c.shown().is_some()) {
        if !units.contains(&c.unit.as_str()) && !c.unit.is_empty() {
            units.push(&c.unit);
        }
    }
    units.join(", ")
}

/// The axis takes the colour of its line if there is only one.
fn axis_ink(doc: &Doc, theme: &Theme, p: usize, side: Side) -> Option<Color32> {
    let mut lines =
        doc.channels.iter().filter(|c| c.on(p) && c.side == side && c.style.on_axis() && c.shown().is_some());
    let only = lines.next().filter(|_| lines.next().is_none())?;
    Some(theme.ink(only.ink).lerp_to_gamma(theme.text, if theme.dark { 0.1 } else { 0.25 }))
}

#[allow(clippy::too_many_arguments)]
fn paint_plot(doc: &mut Doc, st: &mut PlotState, ui: &Ui, env: &Env, p: usize, r: &PlotRects, map: &XMap, ppp: f32) {
    let theme = env.theme;
    let painter = ui.painter().with_clip_rect(ui.clip_rect());
    let grid = Stroke::new(1.0, theme.grid());
    let line_x = |x: f32| (x * ppp).floor() / ppp + 0.5 / ppp;

    let kind = doc.x.as_ref().unwrap().kind;
    for tick in axis::x_ticks(kind, doc.view.0, doc.view.1, r.area.width() as f64 / 90.0) {
        let x = r.area.left() + unlerp(doc.view, tick.at) as f32 * r.area.width();
        if (r.area.left() + 4.0..r.area.right() - 4.0).contains(&x) {
            painter.vline(line_x(x), r.lines.y_range(), grid);
        }
    }
    if r.lines.height() > 8.0 {
        let used =
            |side| doc.channels.iter().any(|c| c.on(p) && c.side == side && c.style.on_axis() && c.shown().is_some());
        let both = [(Side::Left, used(Side::Left)), (Side::Right, used(Side::Right))];
        for (side, _) in both.into_iter().filter(|(_, used)| *used) {
            let view = doc.plots[p].axes[side as usize].view;
            // Only one axis draws grid lines; two sets would not line up.
            let lines = side == Side::Left || !both[0].1;
            let ink = axis_ink(doc, theme, p, side);
            let tick_ink = ink.unwrap_or(theme.overlay);
            let unit = axis_label(doc, p, side);
            let has_unit = !unit.is_empty();
            if has_unit {
                let ink = ink.unwrap_or(theme.overlay);
                let unit = names::cut(ui, unit, medium(FONT), ink, r.area.width() * 0.45);
                // One that is too long for the space beside the plot reaches into it.
                let x = match side {
                    Side::Left => (r.area.left() - 9.0 - unit.size().x).max(r.header.left() + 10.0),
                    Side::Right => (r.area.right() + 9.0).min(r.header.right() - 10.0 - unit.size().x),
                };
                painter.galley(pos2(x, r.lines.top() + 7.0 - unit.size().y / 2.0), unit, ink);
            }
            // Tall plots do not need a label every few millimetres.
            let height = r.lines.height() as f64;
            for tick in axis::number_ticks(view.0, view.1, (height / 31.0).min(3.0 + height / 70.0).max(2.0)) {
                let y = r.lines.bottom() - unlerp(view, tick.at) as f32 * r.lines.height();
                if lines && y < r.lines.bottom() - 2.0 && y > r.lines.top() + 2.0 {
                    let s = if tick.at == 0.0 { Stroke::new(1.0, theme.surface1) } else { grid };
                    painter.hline(r.lines.x_range(), line_x(y), s);
                }
                if has_unit && y < r.lines.top() + 19.0 {
                    continue;
                }
                let (x, align) = match side {
                    Side::Left => (r.area.left() - 9.0, Align2::RIGHT_CENTER),
                    Side::Right => (r.area.right() + 9.0, Align2::LEFT_CENTER),
                };
                // Labels at the very edge would collide with the neighbouring plot.
                let y = y.clamp(r.lines.top() + 4.0, r.lines.bottom() - 4.0);
                let label = painter.text(pos2(x, y), align, tick.label, FontId::proportional(FONT), tick_ink);
                st.ticks[side as usize] = st.ticks[side as usize].max(label.width());
            }
        }
    }

    let (scene, labels) = build_scene(doc, st, env, p, r, map, ppp);
    let gpu = env.gpu.clone();
    let id = env.doc_id << 16 | p as u64;
    let paint = egui_glow::CallbackFn::new(move |info, painter| {
        if let Ok(mut gpu) = gpu.lock() {
            gpu.paint(painter, &info, id, &scene);
        }
    });
    painter.add(egui::PaintCallback { rect: r.area, callback: Arc::new(paint) });

    let height = r.lanes.first().map_or(20.0, |l| l.2.height());
    let font = FontId::proportional((height * 0.62).min(FONT));
    if font.size > 6.0 {
        for (n, (i, k, lane)) in r.lanes.iter().enumerate() {
            let c = &doc.channels[*i];
            let bit = c.shown().and_then(|s| s.lanes[*k].bit);
            if env.folded {
                let name = bit.map_or_else(|| c.name.clone(), |b| c.bit_name(b));
                let g = names::cut(ui, name, font.clone(), theme.subtext, LANE_NAME);
                let at = pos2(lane.left() - 9.0 - g.size().x, lane.center().y - g.size().y / 2.0);
                let rect = Rect::from_min_size(at, g.size()).expand2(vec2(5.0, 1.0));
                if names::react(doc, st, ui, rect, None, ("lane", i, bit), *i) {
                    painter.rect_filled(rect, 4.0, theme.edge());
                }
                painter.galley(at, g, theme.subtext);
            }
            for label in labels.iter().filter(|l| l.lane == n) {
                let from = (lane.left() + label.from).max(lane.left());
                let room = (lane.left() + label.to).min(lane.right()) - from - 10.0;
                let text = painter.layout_no_wrap(label.text.clone(), medium(font.size - 0.5), label.ink);
                // A long text may be cut, but not to a few letters.
                if room > text.size().x.min(70.0) {
                    if room >= text.size().x {
                        st.texts.push((p, n, label.from..=label.to));
                    }
                    let clip = Rect::from_min_size(pos2(from + 6.0, lane.top()), vec2(room, lane.height()));
                    let at = pos2(from + 7.0, lane.center().y - text.size().y / 2.0);
                    painter.with_clip_rect(clip).galley(at, text, label.ink);
                }
            }
        }
    }
    let shown = doc.channels.iter().any(|c| c.on(p) && c.shown().is_some());
    if !shown {
        let font = FontId::proportional(13.0);
        painter.text(r.area.center(), Align2::CENTER_CENTER, "No visible channels", font, theme.overlay);
    }
}

struct BlockLabel {
    lane: usize,
    from: f32,
    to: f32,
    text: String,
    ink: Color32,
}

/// Geometry for the GPU, rebuilt only if something it depends on changed.
fn build_scene(
    doc: &Doc,
    st: &mut PlotState,
    env: &Env,
    p: usize,
    r: &PlotRects,
    map: &XMap,
    ppp: f32,
) -> (Arc<Scene>, Vec<BlockLabel>) {
    let px = |v: f32| (v * ppp).round() as i32;
    let size = [px(r.area.width()), px(r.area.height())];
    let line_height = px(r.lines.height());
    let mut h = DefaultHasher::new();
    let views = [doc.view, doc.plots[p].axes[0].view, doc.plots[p].axes[1].view];
    views.iter().for_each(|v| (v.0.to_bits(), v.1.to_bits()).hash(&mut h));
    let focus = st.focus.filter(|f| doc.channels.get(*f).is_some_and(|c| c.on(p) && c.shown().is_some()));
    (doc.revision, size, line_height, focus, std::ptr::from_ref(env.theme) as usize).hash(&mut h);
    let key = h.finish();

    let dim = |i: usize| if focus.is_some_and(|f| f != i) { 0.22 } else { 1.0 };
    let mut labels = Vec::new();
    let (mut rest, mut blocks) = (Vec::new(), Vec::new());
    for (n, (i, k, rect)) in r.lanes.iter().enumerate() {
        let c = &doc.channels[*i];
        let Some(cache) = c.shown() else { continue };
        let lane = &cache.lanes[*k];
        let (top, bottom) = ((rect.top() - r.area.top()) * ppp, (rect.bottom() - r.area.top()) * ppp);
        let text = doc.is_text(c);
        let pad = (bottom - top) * 0.1;
        let dark = env.theme.dark;
        let ink = env.theme.ink(c.lane_ink(lane.bit));
        let two_state = cache.is_switch(lane);
        for Span { from, to, value } in draw::spans(map, &lane.runs) {
            let resting = value.is_some_and(|v| doc.is_resting(c, two_state, v));
            let (color, alpha): (Color32, f32) = match value {
                _ if resting => (env.theme.surface1, if dark { 0.22 } else { 0.25 }),
                None => (ink, 0.7),
                Some(_) if two_state => (ink, 0.95),
                Some(v) => {
                    let rank = cache.states.partition_point(|s| *s < v);
                    (env.theme.ink(crate::theme::Ink::series(rank)), if dark { 0.34 } else { 0.3 })
                }
            };
            // A pale tint would hide a short code.
            let alpha = if !resting && !two_state && !text { 0.9 } else { alpha };
            // Short faults must stay visible next to hours of nothing.
            let to = if resting { to } else { to.max(from + 2.0 * ppp as f64) };
            let (a, b) = (from.max(-20.0) as f32, to.min(map.width + 20.0) as f32);
            // A hairline between neighbouring blocks keeps equal colours apart.
            let gap = if b - a > 4.0 { 0.5 * ppp } else { 0.0 };
            let block = Block { rect: [a, top + pad, b - gap, bottom - pad], color: fill(color, alpha * dim(*i)) };
            if resting {
                rest.push(block)
            } else {
                blocks.push(block)
            }
            if let Some(v) = value.filter(|_| b - a > 20.0 * ppp) {
                let label = match lane.bit {
                    Some(bit) => c.bit_state(bit, v != 0.0),
                    None => doc.label(c, v),
                };
                let label = label.map(str::to_owned);
                if let Some(text) = label.or_else(|| (!two_state && !resting).then(|| format!("{v}"))) {
                    let ink = match alpha > 0.5 {
                        _ if resting => env.theme.subtext,
                        true if dark => env.theme.crust,
                        _ => env.theme.text,
                    };
                    labels.push(BlockLabel { lane: n, from: a / ppp, to: b / ppp, text, ink });
                }
            }
        }
    }
    if let Some(s) = st.scenes.get(&p).filter(|s| s.key == key) {
        return (s.clone(), labels);
    }

    // Resting blocks go first, so that they never cover a short active one.
    rest.append(&mut blocks);
    let mut scene = Scene { key, size, line_height, blocks: rest, ..Default::default() };
    let markers = map.sparse_samples(9.0 * ppp as f64);
    let mut order: Vec<usize> = (0..doc.channels.len()).filter(|i| doc.channels[*i].on(p)).collect();
    // The emphasised line goes on top.
    order.sort_by_key(|i| focus == Some(*i));
    let mut dense = 0;
    for i in order {
        let c = &doc.channels[i];
        let Some(cache) = c.shown().filter(|_| c.style.on_axis()) else { continue };
        let view = doc.plots[p].axes[c.side as usize].view;
        let mut color = fill(theme_ink(env.theme, c), 1.0);
        color[3] = dim(i);
        let from = scene.points.len();
        draw::line(&mut scene.points, map, &cache.series, view, line_height as f64, c.style == Style::Step);
        let half_width = HALF_WIDTH * if focus == Some(i) { 1.4 } else { 1.0 } * ppp;
        let strength =
            if x_sorted(doc) { draw::fade(&mut scene.points[from..], map.width, 2.0 * half_width, ppp) } else { 1.0 };
        let points = from..scene.points.len();
        let line = Line { points, color, half_width };
        // Dense lines go below the others.
        if strength < 0.75 && focus != Some(i) {
            scene.lines.insert(dense, line);
            dense += 1;
        } else {
            scene.lines.push(line);
        }
        if markers {
            let from = scene.points.len();
            draw::dots(&mut scene.points, map, &cache.series, view, line_height as f64);
            scene.lines.push(Line { points: from..scene.points.len(), color, half_width: 2.4 * ppp });
        }
    }
    let scene = Arc::new(scene);
    st.scenes.insert(p, scene.clone());
    (scene, labels)
}

fn theme_ink(theme: &Theme, c: &Channel) -> Color32 {
    theme.ink(c.ink)
}

/// The x position at the cursor, without the date.
fn time_text(painter: &egui::Painter, x: &XAxis, at: f64, ink: Color32) -> Arc<egui::Galley> {
    painter.layout_no_wrap(axis::x_value(x.kind, at, x.step, x.decimals), medium(12.0), ink)
}

/// `pill` is the center and half the width of the time at the cursor, which stands in place of the labels.
fn paint_x_axis(doc: &Doc, ui: &Ui, env: &Env, rects: &[PlotRects], r: Rect, full: Rect, pill: Option<(f32, f32)>) {
    let Some(x) = &doc.x else { return };
    let theme = env.theme;
    let painter = ui.painter();
    let font = FontId::proportional(FONT);
    let bottom = rects.last().map_or(r.top(), |p| p.area.bottom());
    let mut free = f32::NEG_INFINITY;
    for t in axis::x_ticks(x.kind, doc.view.0, doc.view.1, r.width() as f64 / 90.0) {
        let at = r.left() + unlerp(doc.view, t.at) as f32 * r.width();
        let label = painter.layout_no_wrap(t.label, font.clone(), theme.subtext);
        let half_label = label.size().x / 2.0;
        if pill.is_none_or(|(x, half)| (x - at).abs() > half + half_label + 6.0) {
            painter.galley(pos2(at - half_label, bottom + X_LABEL), label, theme.subtext);
        }
        if let Some(sub) = t.sub {
            let text = painter.layout_no_wrap(sub, font.clone(), theme.overlay);
            let left = (at - text.size().x / 2.0).clamp(full.left() + 4.0, full.right() - text.size().x - 4.0);
            let under_pill = |(x, half): (f32, f32)| left < x + half + 6.0 && left + text.size().x > x - half - 6.0;
            if left > free && !pill.is_some_and(under_pill) {
                free = left + text.size().x + 8.0;
                painter.galley(pos2(left, bottom + X_LABEL + 15.0), text, theme.overlay);
            }
        }
    }
    if x.kind == axis::XKind::Number {
        let unit = if x.unit.is_empty() { String::new() } else { format!(" ({})", x.unit) };
        let name = painter.layout_no_wrap(format!("{}{unit}", x.name), font, theme.overlay);
        let half_name = name.size().x / 2.0;
        if pill.is_none_or(|(x, half)| (x - r.center().x).abs() > half + half_name + 6.0) {
            painter.galley(pos2(r.center().x - half_name, bottom + X_LABEL + 15.0), name, theme.overlay);
        }
    }
}

/// Dashed lines through all plots, with a tag above the first.
fn paint_events(doc: &mut Doc, st: &mut PlotState, ui: &Ui, env: &Env, rects: &[PlotRects], map: &XMap, ppp: f32) {
    let theme = env.theme;
    let painter = ui.painter();
    for i in 0..doc.channels.len() {
        let c = &doc.channels[i];
        let Some(cache) = c.shown().filter(|_| c.style == Style::Events && !doc.is_hidden(c)).cloned() else {
            continue;
        };
        let events = draw::events(map, &cache.lanes[0].runs);
        let color = theme.ink(c.ink);
        let faint = if events.len() > 200 { 0.25 } else { 0.7 };
        for (n, r) in rects.iter().enumerate() {
            // The line reaches up to its tag.
            let top = if n == 0 { r.area.top() - 5.0 } else { r.area.top() };
            for (px, _) in &events {
                let x = r.area.left() + *px as f32 / ppp;
                let ends = [pos2(x, top), pos2(x, r.area.bottom())];
                let stroke = Stroke::new(1.0, color.gamma_multiply(faint));
                if events.len() > 200 {
                    painter.line_segment(ends, stroke);
                } else {
                    painter.add(egui::Shape::dashed_line(&ends, stroke, 3.0, 3.0));
                }
            }
        }
        let Some(top) = rects.first() else { continue };
        for (n, (px, run)) in events.iter().enumerate() {
            let next = events.get(n + 1).map_or(map.width, |e| e.0);
            let room = (next - px) as f32 / ppp - 6.0;
            if room < 24.0 {
                continue;
            }
            let v = cache.lanes[0].runs.value[*run];
            let c = &doc.channels[i];
            let text = doc.label(c, v).map_or_else(|| describe(doc, c, v), str::to_owned);
            let ink = if theme.dark { color } else { color.lerp_to_gamma(theme.text, 0.2) };
            let text = names::cut(ui, text, medium(11.0), ink, room - 10.0);
            let size = vec2(text.size().x + 12.0, 17.0);
            let x = top.area.left() + *px as f32 / ppp;
            let tag = Rect::from_min_size(pos2(x - 1.0, top.area.top() - 22.0), size);
            let hovered = names::react(doc, st, ui, tag, None, ("event", i, n), i);
            painter.rect_filled(tag, 4.0, theme.plot().lerp_to_gamma(color, if hovered { 0.3 } else { 0.18 }));
            painter.with_clip_rect(tag).galley(tag.min + vec2(6.0, (17.0 - text.size().y) / 2.0), text, ink);
        }
    }
}

/// Dashed lines where the clock was set back.
fn paint_jumps(doc: &Doc, ui: &Ui, env: &Env, rects: &[PlotRects], map: &XMap, ppp: f32) {
    for (at, _) in doc.x.iter().flat_map(|x| &x.jumps) {
        for r in rects {
            let x = r.area.left() + map.px(*at) as f32 / ppp;
            if r.area.x_range().contains(x) {
                let line = [pos2(x, r.area.top()), pos2(x, r.area.bottom())];
                let stroke = Stroke::new(1.0, env.theme.warning().gamma_multiply(0.8));
                ui.painter().extend(egui::Shape::dashed_line(&line, stroke, 5.0, 4.0));
            }
        }
    }
}

/// Points out a part of the x axis on all plots.
fn paint_mark(ui: &Ui, env: &Env, rects: &[PlotRects], map: &XMap, ppp: f32, part: Range) {
    let accent = env.theme.accent();
    for r in rects {
        let at = |x: f64| r.area.left() + (map.px(x) as f32 / ppp).clamp(-10.0, r.area.width() + 10.0);
        let band = Rect::from_x_y_ranges(at(part.0)..=at(part.1), r.area.y_range());
        let painter = ui.painter().with_clip_rect(r.area);
        painter.rect(
            // A short event has to be visible, too.
            band.expand2(vec2(1.0, 0.0)),
            0.0,
            accent.gamma_multiply(0.14),
            Stroke::new(1.0, accent.gamma_multiply(0.7)),
            StrokeKind::Outside,
        );
    }
}

fn paint_zoom_box(st: &PlotState, ui: &Ui, env: &Env, rects: &[PlotRects], x_axis: Rect) {
    let Some(zoom_box) = st.zoom_box else { return };
    let Some(to) = ui.input(|i| i.pointer.latest_pos()) else { return };
    let b = Rect::from_two_pos(zoom_box.from, to);
    let accent = env.theme.accent();
    let mut boxes = Vec::new();
    let (x, y) = (b.x_range().intersection(x_axis.x_range()), b.y_range());
    match (zoom_box.target, zoom_box.sides(b)) {
        (Target::Plot(p), (true, true)) => boxes.push(b.intersect(rects_of(rects, p).area)),
        // An x range applies to all plots, so show it on all of them.
        (_, (true, _)) => boxes.extend(rects.iter().map(|r| Rect::from_x_y_ranges(x, r.area.y_range()))),
        (Target::Plot(p) | Target::Y(p, _), (_, true)) => {
            let lines = rects_of(rects, p).lines;
            boxes.push(Rect::from_x_y_ranges(lines.x_range(), y).intersect(lines))
        }
        _ => {}
    }
    for b in boxes {
        ui.painter().rect(
            b,
            2.0,
            accent.gamma_multiply(0.12),
            Stroke::new(1.0, accent.gamma_multiply(0.8)),
            StrokeKind::Inside,
        );
    }
}

/// A line through all plots at the pointer, with a dot on every line and the time below.
fn paint_cursor(doc: &Doc, st: &PlotState, ui: &Ui, env: &Env, rects: &[PlotRects], map: &XMap, ppp: f32) {
    let (Some(row), Some(x), Some(last)) = (st.row, &doc.x, rects.last()) else { return };
    let theme = env.theme;
    let painter = ui.painter();
    let at = map.x[row];
    let sx = last.area.left() + map.px(at) as f32 / ppp;
    if !last.area.x_range().expand(1.0).contains(sx) {
        return;
    }
    for r in rects {
        let p = r.plot;
        painter.vline(sx, r.area.y_range(), Stroke::new(1.0, theme.overlay.gamma_multiply(0.8)));
        for (i, c) in doc.channels.iter().enumerate() {
            let y = line_y(doc, p, r, c, row);
            if c.on(p) && c.style.on_axis() && c.shown().is_some() && r.lines.y_range().contains(y) {
                let size = if st.near == Some(i) { 5.5 } else { 4.5 };
                painter.circle(pos2(sx, y), size, theme.ink(c.ink), Stroke::new(2.0, theme.plot()));
            }
        }
    }
    if env.folded {
        rects.iter().for_each(|r| paint_states(doc, st, painter, theme, r, row, sx));
    }
    // The values stand next to the names, so only the time is needed here.
    let ink = if theme.dark { theme.crust } else { Color32::WHITE };
    let text = time_text(painter, x, at, ink);
    let center = pos2(sx, last.area.bottom() + X_LABEL + 7.5);
    let pill = Rect::from_center_size(center, text.size() + vec2(14.0, 6.0));
    painter.rect_filled(pill, 6.0, theme.text);
    painter.galley(pill.center() - text.size() / 2.0, text, ink);
}

/// What the lanes show at the pointer, where the block there is too short for its text. The column has it otherwise.
fn paint_states(doc: &Doc, st: &PlotState, painter: &egui::Painter, theme: &Theme, r: &PlotRects, row: usize, x: f32) {
    for (n, (i, k, lane)) in r.lanes.iter().enumerate() {
        let c = &doc.channels[*i];
        let Some(cache) = c.shown() else { continue };
        let bit = cache.lanes[*k].bit;
        let set = bit.zip(c.register(row)).is_some_and(|(b, v)| v >> b & 1 == 1);
        let value = if bit.is_some() { f64::from(u8::from(set)) } else { c.at(row) };
        if value.is_nan() || doc.is_resting(c, cache.is_switch(&cache.lanes[*k]), value) {
            continue;
        }
        let written = |(p, lane, part): &(usize, usize, RangeInclusive<f32>)| {
            *p == r.plot && *lane == n && part.contains(&(x - r.area.left()))
        };
        let size = (lane.height() * 0.62).min(FONT);
        if size <= 6.0 || st.texts.iter().any(written) {
            continue;
        }
        let text = match bit {
            Some(b) => c.bit_state(b, set).map(str::to_owned),
            None => Some(describe_at(doc, c, Some(row))),
        };
        let Some(text) = text else { continue };
        let text = painter.layout_no_wrap(text, medium(size), theme.text);
        let tag = vec2(text.size().x + 12.0, lane.height() - 2.0);
        let left = if x + 7.0 + tag.x > r.area.right() { x - 7.0 - tag.x } else { x + 7.0 };
        let tag = Rect::from_min_size(pos2(left, lane.top() + 1.0), tag);
        let edge = Stroke::new(1.0, theme.ink(c.lane_ink(bit)));
        painter.rect(tag, 4.0, theme.window(), edge, StrokeKind::Inside);
        painter.galley(tag.center() - text.size() / 2.0, text, theme.text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, csv, series::Series, theme::Choice};
    use egui::{Event, Modifiers, PointerButton, RawInput};

    /// A window without a screen.
    struct Rig {
        ctx: egui::Context,
        gpu: Arc<Mutex<Gpu>>,
        time: f64,
        /// The keys that are held.
        keys: Modifiers,
        cursor: CursorIcon,
        doc: Doc,
        st: PlotState,
        folded: bool,
    }

    impl Rig {
        fn new() -> Self {
            let rows: String = (0..100).map(|i| format!("{i},{},{}\n", i * i, i * 7 % 13)).collect();
            let table = csv::load(format!("time,a,b\n{rows}").as_bytes(), &Default::default()).unwrap();
            let doc = Doc::for_tests(table, Config::default());
            let ctx = egui::Context::default();
            ctx.set_fonts(crate::theme::fonts());
            let mut rig = Self {
                ctx,
                gpu: Arc::default(),
                time: 0.0,
                keys: Modifiers::NONE,
                cursor: CursorIcon::Default,
                doc,
                st: PlotState::default(),
                folded: false,
            };
            rig.frames(3);
            rig
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.016;
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, vec2(1280.0, 820.0)));
            let mut raw = RawInput { time: Some(self.time), events, screen_rect, ..Default::default() };
            raw.events.insert(0, Event::ModifiersChanged(self.keys));
            let theme = Choice::Mocha.theme(true);
            let env = Env { theme, gpu: &self.gpu, fit_y: false, folded: self.folded, clean: false, doc_id: 1 };
            let (doc, st, mut column) = (&mut self.doc, &mut self.st, names::COLUMN);
            let out = self.ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default().show(ui, |ui| show(doc, st, ui, &env, &mut column));
            });
            self.cursor = out.platform_output.cursor_icon;
            out.drop_without_applying_deltas();
        }

        fn frames(&mut self, n: usize) {
            (0..n).for_each(|_| self.frame(Vec::new()));
        }

        fn wheel(&mut self, lines: f32) {
            let (unit, phase) = (egui::MouseWheelUnit::Line, egui::TouchPhase::Move);
            let source = egui::MouseWheelSource::Unknown;
            let modifiers = Modifiers::default();
            self.frame(vec![Event::MouseWheel { unit, delta: vec2(0.0, lines), phase, source, modifiers }]);
        }

        fn button(&mut self, pos: Pos2, button: PointerButton, pressed: bool) {
            let modifiers = self.keys;
            self.frame(vec![Event::PointerMoved(pos), Event::PointerButton { pos, button, pressed, modifiers }]);
        }
    }

    const PLOT: Pos2 = pos2(800.0, 300.0);

    #[test]
    fn folded_names_leave_room_for_the_plots() {
        let r = Rig::new();
        let full = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0));
        let arrange = |folded, strip| arrange(&r.doc, full, 60.0, 950.0, folded, strip, |v| v);
        for (folded, strip) in [(false, 0.0), (false, STRIP), (true, 0.0), (true, STRIP)] {
            let rects = arrange(folded, strip);
            assert!((rects.last().unwrap().area.bottom() + X_AXIS - full.bottom()).abs() < 0.01);
            for (n, r) in rects.iter().enumerate() {
                assert_eq!(r.header.height(), if folded { names::READOUTS } else { HEADER });
                assert_eq!(r.area.top() - r.header.bottom(), if n == 0 { strip } else { 0.0 });
            }
        }
    }

    #[test]
    fn a_folded_name_opens_the_editor() {
        let mut r = Rig::new();
        r.folded = true;
        r.frames(2);
        assert!(r.st.names.is_idle());
        // The first name stands at the top left of the panel.
        let name = pos2(60.0, 32.0);
        r.button(name, PointerButton::Primary, true);
        r.button(name, PointerButton::Primary, false);
        r.frames(2);
        assert!(!r.st.names.is_idle());
    }

    #[test]
    fn scrolling_moves_x_only_and_a_reset_ends_it() {
        let mut r = Rig::new();
        let y = r.doc.plots[0].axes[0].view;
        r.frame(vec![Event::PointerMoved(PLOT)]);
        (0..4).for_each(|_| r.wheel(3.0));
        let full = r.doc.full_view();
        assert!(r.doc.view.1 - r.doc.view.0 < full.1 - full.0);
        assert!(r.doc.plots[0].axes[0].view == y && !r.doc.plots[0].axes[0].manual);
        // The wheel is still running out.
        reset(&mut r.doc, &mut r.st);
        r.frames(60);
        assert_eq!(r.doc.view, full);
        r.wheel(3.0);
        r.frames(60);
        assert_ne!(r.doc.view, full);
    }

    #[test]
    fn plots_are_hidden_and_resized() {
        let mut r = Rig::new();
        let copy = r.doc.duplicate(0);
        r.doc.duplicate(1);
        r.frames(3);
        let heights = |r: &Rig| r.doc.plots.iter().map(|p| p.height).collect::<Vec<_>>();
        let before = heights(&r);
        assert_eq!(before.len(), 3);
        // The gap between the first two of three equal plots.
        let gap = (200..340).map(|y| pos2(800.0, y as f32)).find(|at| {
            r.frame(vec![Event::PointerMoved(*at)]);
            r.frames(1);
            r.cursor == CursorIcon::ResizeRow
        });
        let gap = gap.expect("a gap to drag") + vec2(0.0, 3.0);
        r.button(gap, PointerButton::Primary, true);
        r.frame(vec![Event::PointerMoved(gap + vec2(0.0, 60.0))]);
        r.button(gap + vec2(0.0, 60.0), PointerButton::Primary, false);
        let after = heights(&r);
        assert!(after[0] > 1.1 && after[1] < 0.9 && after[2] == 1.0, "{after:?}");
        assert!((after.iter().sum::<f32>() - 3.0).abs() < 1e-4);
        r.doc.plots[0].hidden = true;
        r.frame(vec![Event::PointerMoved(pos2(800.0, 100.0))]);
        r.frames(2);
        assert!(r.st.row.is_some() && r.st.near.is_none_or(|i| r.doc.channels[i].plot != Some(0)));
        // Rows of a hidden plot do not react.
        r.doc.toggle(0);
        assert!(!r.doc.plots[0].hidden && r.doc.channels[copy].visible);
        r.frames(2);
    }

    #[test]
    fn an_interrupted_glide_arrives() {
        let mut r = Rig::new();
        r.doc.view = (40.0, 50.0);
        r.frames(1);
        reset(&mut r.doc, &mut r.st);
        r.frames(3);
        assert!(r.st.glide.is_some() && r.doc.view != r.doc.full_view());
        r.st.land(&mut r.doc);
        r.frames(1);
        assert_eq!(r.doc.view, r.doc.full_view());
    }

    /// Drags from the middle of the first plot, and returns whether x and y were zoomed.
    fn drag(r: &mut Rig, button: PointerButton, modifiers: Modifiers, by: egui::Vec2) -> (bool, bool) {
        let (x, y) = (r.doc.view, r.doc.plots[0].axes[0].view);
        r.keys = modifiers;
        r.button(PLOT, button, true);
        r.frame(vec![Event::PointerMoved(PLOT + by / 2.0)]);
        r.frame(vec![Event::PointerMoved(PLOT + by)]);
        assert!(r.st.zoom_box.is_some());
        r.button(PLOT + by, button, false);
        r.frames(30);
        let shorter = |a: Range, b: Range| a.1 - a.0 < (b.1 - b.0) * 0.9;
        (shorter(r.doc.view, x), shorter(r.doc.plots[0].axes[0].view, y))
    }

    #[test]
    fn a_drag_over_time_selects_what_its_button_and_keys_say() {
        use PointerButton::{Primary, Secondary};
        let range = [(Secondary, Modifiers::NONE), (Primary, Modifiers::SHIFT)];
        let boxed = [(Secondary, Modifiers::COMMAND), (Primary, Modifiers::COMMAND)];
        for height in [0.0, 11.0, 13.0, 100.0] {
            for (button, keys) in range {
                assert_eq!(drag(&mut Rig::new(), button, keys, vec2(100.0, height)), (true, false), "{height}");
            }
            for (button, keys) in boxed {
                let zooms = height > 4.0;
                assert_eq!(drag(&mut Rig::new(), button, keys, vec2(100.0, height)), (zooms, zooms), "{height}");
            }
        }
    }

    #[test]
    fn boxes_on_curves_zoom_and_flat_or_narrow_ones_select_a_range() {
        for (by, zooms) in
            [((100.0, 100.0), (true, true)), ((100.0, 3.0), (true, false)), ((3.0, 100.0), (false, true))]
        {
            let mut r = Rig::new();
            let x = r.doc.x.as_mut().unwrap();
            x.curve = Some(Arc::new(Series::new(x.values.clone())));
            assert_eq!(drag(&mut r, PointerButton::Secondary, Modifiers::NONE, by.into()), zooms, "{by:?}");
        }
    }

    #[test]
    fn a_box_does_not_outlive_its_button() {
        let mut r = Rig::new();
        r.st.zoom_box = Some(ZoomBox { target: Target::Plot(0), from: PLOT, selects: Selects::Any });
        r.frames(1);
        assert!(r.st.zoom_box.is_none());
    }
}
