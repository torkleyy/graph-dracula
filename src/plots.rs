//! The stacked plots: layout, pan and zoom, painting and the cursor readout.

mod tooltip;
mod touch;

use crate::{
    axis,
    config::{Side, Style},
    doc::{Channel, Doc, Range, XAxis},
    draw::{self, Fade, Grid, Span, XMap},
    events,
    gpu::{Block, Gpu, Line, Placed, Scene},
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
/// On a touch screen, the plots scroll before their lines get lower than this.
const TOUCHED: f32 = 118.0;
/// With names above the lanes: the height of these and of a name.
const BAR: f32 = 17.0;
const CAPTION: f32 = 18.0;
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
    grid: Grid,
    touch: touch::State,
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
    /// Then they stand in the plots as a legend.
    pub legend: bool,
    /// The values stand next to the pointer, too.
    pub tooltip: bool,
    /// The last input came from a finger, which cannot hover and needs more room.
    pub touch: bool,
    /// The names of lanes stand above these, too, as there is no room beside them.
    pub compact: bool,
    /// For a picture: without the pointer's traces and the buttons.
    pub clean: bool,
    /// More of the rows are on their way.
    pub loading: bool,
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

impl PlotRects {
    fn moved(self, by: f32) -> Self {
        let to = |r: Rect| r.translate(vec2(0.0, by));
        let lanes = self.lanes.into_iter().map(|(i, k, r)| (i, k, to(r))).collect();
        Self { header: to(self.header), area: to(self.area), lines: to(self.lines), lanes, ..self }
    }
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

/// Moves what is in view by as many points.
fn pan_x(doc: &mut Doc, x_axis: Rect, by: f32) {
    let by = by as f64 / x_axis.width() as f64 * (doc.view.1 - doc.view.0);
    doc.view = limit_x(doc, (doc.view.0 - by, doc.view.1 - by));
}

fn pan_y(doc: &mut Doc, lines: Rect, (p, side): (usize, Side), by: f32) {
    let a = &mut doc.plots[p].axes[side as usize];
    let by = by as f64 / lines.height().max(1.0) as f64 * (a.view.1 - a.view.0);
    a.view = (a.view.0 + by, a.view.1 + by);
    a.manual = true;
}

/// What is `at` this point of the screen stays there. But the latest rows of a stream stay in view, or it would no longer
/// go along with them.
fn zoom_x(doc: &mut Doc, x_axis: Rect, at: f32, factor: f64) {
    if doc.live && x_sorted(doc) && doc.follows() {
        let (end, (from, to)) = (doc.full_view().1, doc.view);
        doc.view = limit_x(doc, (end - (end - from) * factor, end + (to - end) * factor));
        return;
    }
    let at = unlerp((x_axis.left() as f64, x_axis.right() as f64), at as f64);
    doc.view = limit_x(doc, zoom(doc.view, at, factor));
}

fn zoom_y(doc: &mut Doc, lines: Rect, (p, side): (usize, Side), at: f32, factor: f64) {
    let at = ((lines.bottom() - at) / lines.height().max(1.0)).clamp(0.0, 1.0) as f64;
    let a = &mut doc.plots[p].axes[side as usize];
    let v = zoom(a.view, at, factor);
    if (1e-12..1e15).contains(&(v.1 - v.0)) {
        a.view = v;
        a.manual = true;
    }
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
    st.names.touch = env.touch;
    if !env.touch {
        st.touch = Default::default();
    }
    let ppp = ui.pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let all = ui.available_rect_before_wrap();
    ui.allocate_rect(all, Sense::hover());
    // Long labels widen the margins, in steps so that the plots stay put while zooming.
    let widen = |margin: f32, label: f32| margin.max(((label + 16.0) / 8.0).ceil() * 8.0);
    let ticks = std::mem::take(&mut st.ticks);
    // Narrow screens only have room for what the labels need.
    let (pad, axis) = if env.compact { (5.0, 32.0) } else { (PAD, Y_AXIS) };
    let (left, right) = (widen(axis, ticks[0]), widen(axis, ticks[1]));
    let full = Rect::from_min_max(all.min + vec2(pad, 6.0), all.max - vec2(pad, pad));
    let names = if !env.folded { column.clamp(150.0, (all.width() * 0.4).max(150.0)).round() } else { 0.0 };
    st.names.beside = full.left() + names;
    let seen = |c: &Channel| c.shown().is_some() && !doc.is_hidden(c);
    let has_right = doc.channels.iter().any(|c| seen(c) && c.side == Side::Right && c.style.on_axis());
    let has_events = doc.channels.iter().any(|c| c.style == Style::Events && seen(c));
    let left = if env.folded && !env.compact { left.max(lane_names(doc, ui)) } else { left };
    let x0 = snap(full.left() + names + left);
    let x1 = snap(full.right() - if has_right { right } else { MARGIN }).max(x0 + 40.0);
    let strip = if has_events { STRIP } else { 0.0 };
    let panel = full.with_min_x(full.left() + names);
    let legend = env.folded && env.legend;
    let fit = Fit { folded: env.folded, legend, compact: env.compact, touch: env.touch, strip };
    let rects = arrange(doc, panel, x0, x1, fit, snap);
    let x_axis = Rect::from_min_max(pos2(x0, full.bottom() - X_AXIS), pos2(x1, full.bottom()));
    // What does not fit is scrolled, above the x axis.
    let over = rects.last().map_or(0.0, |r| r.area.bottom() - x_axis.top());
    st.touch.over = if env.touch && over > 1.0 { over } else { 0.0 };
    st.touch.scroll = st.touch.scroll.clamp(0.0, st.touch.over);
    let scroll = st.touch.scroll;
    let rects: Vec<PlotRects> = rects.into_iter().map(|r| r.moved(-snap(scroll))).collect();
    let mut inner = ui.new_child(egui::UiBuilder::new().max_rect(all));
    if st.touch.over > 0.0 {
        let screen = Rect::from_x_y_ranges(all.x_range(), full.top() + 1.0..=x_axis.top());
        inner.set_clip_rect(screen.intersect(ui.clip_rect()));
    }
    let inner = &mut inner;
    paint_panel(ui, inner, env, &rects, panel, full);

    let hover = interact(doc, st, ui, inner, env, &rects, x_axis).filter(|_| !env.clean);
    if st.touch.scroll != scroll {
        ui.ctx().request_repaint();
    }

    let width = ((x1 - x0) * ppp).round() as u32;
    settle_views(doc, st, ui, env);
    let Some(x) = &doc.x else { return };
    let (values, curve) = (x.values.clone(), x.curve.clone());
    let map = XMap::on(&mut st.grid, &values, doc.view, width, curve.as_deref());

    let cursor = hover.filter(|(t, _)| !matches!(t, Target::Y(..)));
    st.row = cursor.and_then(|(_, pos)| nearest_row(doc, &map, &rects, pos, x0, ppp));
    if env.touch {
        // It may be from before the file changed.
        st.touch.pin = st.touch.pin.filter(|row| *row < map.x.len());
        let at = |row: usize| x0 + map.px(map.x.at(row)) as f32 / ppp;
        touch::place(st, at, |pos| nearest_row(doc, &map, &rects, pos, x0, ppp));
        st.row = st.touch.pin.filter(|_| !env.clean);
    }
    st.near = cursor.zip(st.row).and_then(|((_, pos), row)| nearest_channel(doc, &rects, pos, row));
    st.texts.clear();
    let (mut placed, mut labels) = (Vec::new(), Vec::new());
    let not_loaded = bands(&doc.not_loaded(), &map);
    for (n, r) in rects.iter().enumerate() {
        paint_grid(doc, st, inner, env, r.plot, r, ppp);
        paint_not_loaded(&not_loaded, inner, env, r, n == 0, ppp);
        let (scene, own) = build_scene(doc, st, env, r.plot, r, &map, ppp);
        placed.push(Placed { id: env.doc_id << 16 | r.plot as u64, area: r.area, scene });
        labels.push(own);
    }
    // One for all plots is less work than one for each.
    let gpu = env.gpu.clone();
    let paint = egui_glow::CallbackFn::new(move |info, painter| {
        if let Ok(mut gpu) = gpu.lock() {
            gpu.paint(painter, &info, &placed);
        }
    });
    inner.painter().add(egui::PaintCallback { rect: full, callback: Arc::new(paint) });
    for (r, labels) in rects.iter().zip(&labels) {
        paint_lane_labels(doc, st, inner, env, r, labels);
    }
    if st.ticks != ticks {
        ui.ctx().request_repaint();
    }
    let focus = st.focus.take();
    // A pill with the time covers labels of the x axis.
    let pill = st.row.zip(doc.x.as_ref()).map(|(row, x)| {
        let half = pill_size(&time_text(ui.painter(), x, map.x.at(row), Color32::WHITE), env).x / 2.0;
        (x0 + map.px(map.x.at(row)) as f32 / ppp, half)
    });
    let pill = pill.map(|(x, half)| (pill_center(x, half, full, env), half));
    paint_x_axis(doc, ui, env, &rects, x_axis, full, pill);
    paint_events(doc, st, inner, env, &rects, &map, ppp);
    paint_jumps(doc, inner, env, &rects, &map, ppp);
    if let Some(part) = st.mark.take().filter(|_| !env.clean) {
        paint_mark(inner, env, &rects, &map, ppp, part);
    }

    // Names come after the plots, since they react to the pointer first.
    let rest = x_sorted(doc).then(|| map.nearest(map.width)).flatten();
    let resting = rest.filter(|_| !env.clean);
    let next = |ui: &Ui| ui.ctx().graphics_mut(|g| g.entry(ui.layer_id()).next_idx().0);
    let first = next(inner);
    for r in &rects {
        let p = r.plot;
        if legend {
            let values = names::Values { shown: !env.tooltip, rest: resting };
            names::legend(doc, st, inner, env.theme, p, r, values, env.clean);
        }
        if env.compact {
            if !legend {
                names::grid(doc, st, inner, env.theme, p, r, resting);
            }
            names::captions(doc, st, inner, env.theme, r, CAPTION, resting);
        } else if env.folded {
            if !legend {
                names::readouts(doc, st, inner, env.theme, p, r, resting);
            }
        } else {
            let x = egui::Rangef::new(full.left(), full.left() + names - 10.0);
            names::track(doc, st, inner, env.theme, p, r, x, resting);
        }
    }
    let legends = if legend { first..next(inner) } else { 0..0 };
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
    let on_plot = matches!(hover, Some((Target::Plot(_), _))) || env.touch;
    if on_plot && st.zoom_box.is_none() && unchanged {
        // It would be in the way of whatever the pointer does there.
        let busy = !st.names.is_idle() || egui::Popup::is_any_open(ui.ctx()) || ui.input(|i| i.pointer.any_down());
        let told = hover.filter(|_| env.tooltip && !busy);
        let told = told.and_then(|(t, pos)| if let Target::Plot(p) = t { Some((p, pos)) } else { None });
        let pill = paint_cursor(doc, st, ui, inner, env, &rects, &map, ppp, x_axis, full, told.map(|t| t.0));
        if let Some((p, pos)) = told {
            tooltip::paint(doc, st, ui, env, p, pos, x_axis.top());
        }
        if let Some(pill) = pill.filter(|_| env.touch) {
            touch::drag_cursor(st, ui, &map, x0, pill);
        }
    }
    // The legends stand above the line at the pointer.
    ui.ctx().graphics_mut(|g| {
        let all = g.entry(ui.layer_id());
        for i in legends {
            let mut moved = None;
            all.mutate_shape(egui::layers::ShapeIdx(i), |s| {
                moved = Some((s.clip_rect, std::mem::replace(&mut s.shape, egui::Shape::Noop)));
            });
            moved.into_iter().for_each(|(clip, shape)| _ = all.add(clip, shape));
        }
    });
    if st.touch.over > 0.0 && !env.clean {
        // How much there is above and below.
        let track = inner.clip_rect().shrink2(vec2(0.0, 8.0));
        let all = track.height() + st.touch.over;
        let bar = vec2(3.0, track.height() * track.height() / all);
        let top = track.top() + track.height() * st.touch.scroll / all;
        let bar = Rect::from_min_size(pos2(full.right() - 5.0, top), bar);
        ui.painter().rect_filled(bar, 1.5, env.theme.surface2);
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
fn paint_panel(ui: &Ui, inner: &Ui, env: &Env, rects: &[PlotRects], panel: Rect, full: Rect) {
    let edge = Stroke::new(1.0, env.theme.edge());
    let color = Color32::from_black_alpha(if env.theme.dark { 48 } else { 16 });
    let shadow = egui::epaint::Shadow { offset: [0, 2], blur: 14, spread: 0, color };
    ui.painter().add(shadow.as_shape(panel, 12.0));
    ui.painter().rect(panel, 12.0, env.theme.plot(), edge, StrokeKind::Inside);
    for r in rects.iter().skip(1) {
        inner.painter().hline(full.x_range(), r.header.top().round(), edge);
    }
}

fn x_sorted(doc: &Doc) -> bool {
    doc.x.as_ref().is_some_and(XAxis::sorted)
}

/// How the plots share the height.
#[derive(Clone, Copy, Default)]
struct Fit {
    folded: bool,
    legend: bool,
    compact: bool,
    /// They may get higher than what is there.
    touch: bool,
    /// The room for the names of events, between the first plot and what stands above it.
    strip: f32,
}

fn arrange(doc: &Doc, full: Rect, x0: f32, x1: f32, fit: Fit, snap: impl Fn(f32) -> f32) -> Vec<PlotRects> {
    let Fit { folded, legend, compact, touch, strip } = fit;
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
    let header = |p: usize| match named(p) && !legend {
        true if compact => names::grid_height(doc, p),
        true if folded => names::READOUTS,
        _ => HEADER,
    };
    let headers: f32 = shown.iter().map(|p| header(*p)).sum();
    let room = full.height() - X_AXIS - strip - headers - GAP * (shown.len() as f32 - 1.0);
    let caption = if compact { CAPTION } else { 0.0 };
    // Many lanes shrink before they squeeze out the lines.
    let lane = match touch {
        true if compact => BAR,
        true => LANE,
        false => LANE.min(room * 0.6 / lane_count.max(1) as f32).max(3.0),
    };
    let lined = shown.iter().filter(|p| has_lines[**p]);
    let weight: f32 = lined.clone().map(|p| doc.plots[*p].height).sum();
    let least = if touch { TOUCHED * lined.count() as f32 } else { 40.0 };
    let free = (room - (lane + caption) * lane_count as f32).max(least);
    let mut y = full.top();
    let mut out = Vec::new();
    for p in shown {
        let plot = &doc.plots[p];
        let header = Rect::from_min_max(pos2(full.left(), y), pos2(full.right(), y + header(p)));
        let top = snap(header.bottom() + if out.is_empty() { strip } else { 0.0 });
        let line_bottom = if has_lines[p] { snap(top + free * plot.height / weight.max(0.01)) } else { top };
        let mut lane_top = line_bottom;
        let rows = lanes[p].iter().map(|(i, k)| {
            lane_top += caption;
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
    inner: &Ui,
    env: &Env,
    rects: &[PlotRects],
    x_axis: Rect,
) -> Option<(Target, Pos2)> {
    let theme = env.theme;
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
    if env.touch {
        touch::begin(doc, st, ui, &areas, rects, x_axis, inner.clip_rect().with_max_y(x_axis.top()));
    }
    let mut hover = None;
    for (target, rect) in areas {
        let ui = if target == Target::X { ui } else { inner };
        let r = ui.interact(rect, base.with(target), Sense::click_and_drag());
        if env.touch {
            touch::act(doc, st, ui, rects, x_axis, target, &r);
        } else {
            act(doc, st, ui, rects, x_axis, target, &r);
        }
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
    if env.touch {
        // A finger does not hover, and would hardly hit the gaps between the plots when it is to scroll.
        return None;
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

fn y_axes(target: Target) -> Vec<(usize, Side)> {
    match target {
        Target::Plot(p) => vec![(p, Side::Left), (p, Side::Right)],
        Target::Y(p, side) => vec![(p, side)],
        Target::X => Vec::new(),
    }
}

/// Lets a plot or an axis show everything again.
fn reset_target(doc: &mut Doc, st: &mut PlotState, target: Target) {
    st.glide = None;
    st.jump = Some(View::of(doc));
    if !matches!(target, Target::Y(..)) {
        doc.view = doc.full_view();
    }
    y_axes(target).iter().for_each(|(p, s)| doc.plots[*p].axes[*s as usize].manual = false);
}

fn act(doc: &mut Doc, st: &mut PlotState, ui: &Ui, rects: &[PlotRects], x_axis: Rect, target: Target, r: &Response) {
    let (keys, scroll, pinch) = ui.input(|i| (i.modifiers, i.smooth_scroll_delta(), i.zoom_delta()));
    let moves_x = !matches!(target, Target::Y(..));
    let y_axes = y_axes(target);
    // Over time, y stays as it is while x moves, or the lines would soon be out of sight. Curves move freely.
    let moves_y = matches!(target, Target::Y(..)) || !x_sorted(doc);

    if r.double_clicked() {
        reset_target(doc, st, target);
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
            pan_x(doc, x_axis, d.x);
        }
        if d.y != 0.0 {
            for (p, s) in &y_axes {
                // An axis that was zoomed has more to show above and below.
                if moves_y || doc.plots[*p].axes[*s as usize].manual {
                    pan_y(doc, rects_of(rects, *p).lines, (*p, *s), d.y);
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
            zoom_x(doc, x_axis, pos.x, factor);
        }
        for (p, s) in y_axes.iter().filter(|_| moves_y) {
            zoom_y(doc, rects_of(rects, *p).lines, (*p, *s), pos.y, factor);
        }
    }
    // With shift held, a mouse wheel scrolls sideways, too.
    if moves_x && scroll.x != 0.0 {
        pan_x(doc, x_axis, scroll.x);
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
                let (dx, dy) = away(map.x.at(i), cache.series.values.at(i));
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

/// The grid lines and the labels of the y axes.
fn paint_grid(doc: &Doc, st: &mut PlotState, ui: &Ui, env: &Env, p: usize, r: &PlotRects, ppp: f32) {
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
}

/// The names of the lanes, and what is in their blocks.
fn paint_lane_labels(doc: &mut Doc, st: &mut PlotState, ui: &Ui, env: &Env, r: &PlotRects, labels: &[BlockLabel]) {
    let (p, theme) = (r.plot, env.theme);
    let painter = ui.painter().with_clip_rect(ui.clip_rect());
    let height = r.lanes.first().map_or(20.0, |l| l.2.height());
    let font = FontId::proportional((height * 0.62).min(FONT));
    if font.size > 6.0 {
        for (n, (i, k, lane)) in r.lanes.iter().enumerate() {
            let c = &doc.channels[*i];
            let bit = c.shown().and_then(|s| s.lanes[*k].bit);
            if env.folded && !env.compact {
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
        let half_width = HALF_WIDTH * if focus == Some(i) { 1.4 } else { 1.0 } * ppp;
        let mut fade = x_sorted(doc).then(|| Fade::new(map.width, 2.0 * half_width, ppp));
        let step = c.style == Style::Step;
        draw::line(&mut scene.points, map, &cache.series, view, line_height as f64, step, fade.as_mut());
        let strength = fade.map_or(1.0, |f| f.finish(&mut scene.points[from..]));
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
    let bottom = rects.last().map_or(r.top(), |p| end_of(p, r, env));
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

/// Where parts of the x axis are in a plot, in pixels. Those without a visible gap between them are one.
fn bands(parts: &[Range], map: &XMap) -> Vec<(f32, f32)> {
    let mut out: Vec<(f32, f32)> = Vec::new();
    for (from, to) in parts {
        let at = |x: f64| map.px(x).clamp(0.0, map.width) as f32;
        let (from, to) = (at(*from), at(*to));
        match out.last_mut() {
            Some(last) if from >= last.0 && from < last.1 + 1.0 => last.1 = last.1.max(to),
            _ if to > from => out.push((from, to)),
            _ => {}
        }
    }
    out
}

/// Marks where the files of a folder are not loaded.
fn paint_not_loaded(bands: &[(f32, f32)], ui: &Ui, env: &Env, r: &PlotRects, label: bool, ppp: f32) {
    let theme = env.theme;
    let text = if env.loading { "Loading …" } else { "Not loaded" };
    for (from, to) in bands {
        let at = |x: &f32| r.area.left() + x / ppp;
        let band = Rect::from_x_y_ranges(at(from)..=at(to), r.area.y_range());
        ui.painter().rect_filled(band, 0.0, theme.window());
        if label {
            let text = ui.painter().layout_no_wrap(text.into(), FontId::proportional(FONT), theme.overlay);
            if band.width() > text.size().x + 16.0 {
                let at = pos2(band.center().x, r.lines.center().y) - text.size() / 2.0;
                ui.painter().galley(at, text, theme.overlay);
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

/// Where the last plot ends, or what is in view of it.
fn end_of(last: &PlotRects, x_axis: Rect, env: &Env) -> f32 {
    if env.touch { last.area.bottom().min(x_axis.top()) } else { last.area.bottom() }
}

/// The size of the time at the cursor. A finger can drag it, which arrows at its ends show.
fn pill_size(text: &egui::Galley, env: &Env) -> egui::Vec2 {
    text.size() + if env.touch { vec2(40.0, 9.0) } else { vec2(14.0, 6.0) }
}

/// On touch screens, the plots reach to the edges, where the time has to stay in sight.
fn pill_center(x: f32, half: f32, full: Rect, env: &Env) -> f32 {
    if env.touch { x.min(full.right() - half - 2.0).max(full.left() + half + 2.0) } else { x }
}

/// A line through all plots at the pointer, with a dot on every line and the time below. Returns where that is.
/// The values of the plot that is `told` stand on a card.
#[allow(clippy::too_many_arguments)]
fn paint_cursor(
    doc: &Doc,
    st: &PlotState,
    ui: &Ui,
    inner: &Ui,
    env: &Env,
    rects: &[PlotRects],
    map: &XMap,
    ppp: f32,
    x_axis: Rect,
    full: Rect,
    told: Option<usize>,
) -> Option<Rect> {
    let (row, x, last) = (st.row?, doc.x.as_ref()?, rects.last()?);
    let theme = env.theme;
    let painter = inner.painter();
    let at = map.x.at(row);
    let sx = last.area.left() + map.px(at) as f32 / ppp;
    if !last.area.x_range().expand(1.0).contains(sx) {
        return None;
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
    if env.folded && !env.compact {
        let others = rects.iter().filter(|r| told != Some(r.plot));
        others.for_each(|r| paint_states(doc, st, painter, theme, r, row, sx));
    }
    // The values stand next to the names, so only the time is needed here.
    let ink = if theme.dark { theme.crust } else { Color32::WHITE };
    let painter = ui.painter();
    let text = time_text(painter, x, at, ink);
    let size = pill_size(&text, env);
    let center = pos2(pill_center(sx, size.x / 2.0, full, env), end_of(last, x_axis, env) + X_LABEL + 7.5);
    let pill = Rect::from_center_size(center, size);
    painter.rect_filled(pill, if env.touch { 9.0 } else { 6.0 }, theme.text);
    if env.touch && map.curve.is_none() {
        for d in [-1.0, 1.0] {
            let tip = center + vec2(d * (size.x / 2.0 - 7.0), 0.0);
            let arrow = vec![tip + vec2(-3.5 * d, -3.5), tip, tip + vec2(-3.5 * d, 3.5)];
            painter.add(egui::Shape::line(arrow, Stroke::new(1.5, ink)));
        }
    }
    painter.galley(pill.center() - text.size() / 2.0, text, ink);
    Some(pill)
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
        legend: bool,
        tooltip: bool,
        phone: bool,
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
                legend: false,
                tooltip: false,
                phone: false,
            };
            rig.frames(3);
            rig
        }

        fn frame(&mut self, events: Vec<Event>) {
            self.time += 0.016;
            let size = if self.phone { PHONE } else { vec2(1280.0, 820.0) };
            let screen_rect = Some(Rect::from_min_size(Pos2::ZERO, size));
            let mut raw = RawInput { time: Some(self.time), events, screen_rect, ..Default::default() };
            raw.events.insert(0, Event::ModifiersChanged(self.keys));
            let theme = Choice::Mocha.theme(true);
            let env = Env {
                theme,
                gpu: &self.gpu,
                fit_y: false,
                folded: self.folded || self.phone,
                legend: self.legend,
                tooltip: self.tooltip,
                touch: self.phone,
                compact: self.phone,
                clean: false,
                loading: false,
                doc_id: 1,
            };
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
    const PHONE: egui::Vec2 = vec2(390.0, 664.0);
    /// On the first plot of a phone.
    const SPOT: Pos2 = pos2(200.0, 150.0);

    /// Fingers, in the way in which browsers report them: each press and release comes twice, first as if it were
    /// of a mouse. All of them move the pointer, but mostly the first one does.
    impl Rig {
        fn phone(plots: usize) -> Self {
            let mut rig = Self::new();
            (1..plots).for_each(|_| _ = rig.doc.duplicate(0));
            rig.phone = true;
            rig.frames(3);
            rig
        }

        fn touch(&mut self, id: u64, pos: Pos2, first: Pos2, phase: egui::TouchPhase) {
            let (device_id, id) = (egui::TouchDeviceId(0), egui::TouchId(id));
            let touch = Event::Touch { device_id, id, phase, pos, force: None };
            let button = |pos, pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            match phase {
                egui::TouchPhase::Start => {
                    self.frame(vec![button(pos, true)]);
                    self.frame(vec![button(first, true), touch]);
                }
                egui::TouchPhase::Move => self.frame(vec![Event::PointerMoved(first), touch]),
                _ => {
                    self.frame(vec![button(pos, false)]);
                    self.frame(vec![button(first, false), Event::PointerGone, touch]);
                }
            }
        }

        fn tap(&mut self, at: Pos2) {
            self.touch(1, at, at, egui::TouchPhase::Start);
            self.touch(1, at, at, egui::TouchPhase::End);
        }

        fn swipe(&mut self, from: Pos2, by: egui::Vec2) {
            self.touch(1, from, from, egui::TouchPhase::Start);
            for n in 1..=8 {
                let at = from + by * (n as f32 / 8.0);
                self.touch(1, at, at, egui::TouchPhase::Move);
            }
            self.touch(1, from + by, from + by, egui::TouchPhase::End);
        }

        /// Two fingers around a point go from one distance to the other.
        fn pinch(&mut self, center: Pos2, from: egui::Vec2, to: egui::Vec2) {
            let ends = |half: egui::Vec2| (center - half, center + half);
            let (a, b) = ends(from);
            self.touch(1, a, a, egui::TouchPhase::Start);
            self.touch(2, b, a, egui::TouchPhase::Start);
            for n in 1..=8 {
                let (a, b) = ends(from + (to - from) * (n as f32 / 8.0));
                self.touch(1, a, a, egui::TouchPhase::Move);
                self.touch(2, b, a, egui::TouchPhase::Move);
            }
            let (a, b) = ends(to);
            self.touch(2, b, a, egui::TouchPhase::End);
            self.touch(1, a, a, egui::TouchPhase::End);
            self.frames(2);
        }

        fn y(&self) -> Range {
            self.doc.plots[0].axes[0].view
        }
    }

    fn near(a: Range, b: Range) -> bool {
        let slack = (b.1 - b.0).abs() * 1e-3;
        (a.0 - b.0).abs() < slack && (a.1 - b.1).abs() < slack
    }

    #[test]
    fn a_tap_places_the_cursor_until_the_next_one() {
        let mut r = Rig::phone(1);
        assert_eq!(r.st.row, None);
        r.tap(SPOT);
        r.frames(60);
        let row = r.st.row.expect("a cursor");
        assert!((20..80).contains(&row));
        // It stays at its sample while the view moves.
        r.swipe(SPOT + vec2(0.0, 40.0), vec2(-80.0, 0.0));
        r.frames(200);
        assert_eq!(r.st.row, Some(row));
        r.doc.view = r.doc.full_view();
        r.tap(SPOT + vec2(60.0, 0.0));
        r.frames(60);
        let next = r.st.row.expect("a cursor");
        assert!(next > row);
        // A tap on the cursor removes it.
        r.tap(SPOT + vec2(63.0, 30.0));
        r.frames(2);
        assert_eq!(r.st.row, None);
    }

    #[test]
    fn a_double_tap_resets_and_leaves_the_cursor() {
        let mut r = Rig::phone(1);
        r.doc.view = (40.0, 50.0);
        r.tap(SPOT);
        r.frames(60);
        let row = r.st.row.expect("a cursor");
        r.tap(SPOT + vec2(50.0, 0.0));
        r.tap(SPOT + vec2(50.0, 0.0));
        r.frames(60);
        assert_eq!((r.doc.view, r.st.row), (r.doc.full_view(), Some(row)));
    }

    #[test]
    fn a_swipe_pans_or_scrolls() {
        let mut r = Rig::phone(8);
        r.doc.view = (40.0, 50.0);
        let y = r.y();
        assert!(r.st.touch.over > 100.0, "{}", r.st.touch.over);
        // A slanted one only does what it began with.
        r.swipe(SPOT, vec2(-100.0, 30.0));
        r.frames(1);
        let view = r.doc.view;
        assert!(view.0 > 41.0 && (view.1 - view.0 - 10.0).abs() < 1e-6 && r.st.touch.scroll == 0.0, "{view:?}");
        // It runs out.
        r.frames(200);
        let view = r.doc.view;
        r.frames(5);
        assert_eq!(r.doc.view, view);
        r.swipe(SPOT + vec2(0.0, 200.0), vec2(20.0, -120.0));
        r.frames(1);
        assert!(r.st.touch.scroll > 80.0 && r.doc.view == view && near(r.y(), y), "{}", r.st.touch.scroll);
        r.swipe(SPOT, vec2(0.0, 2000.0));
        r.frames(300);
        assert_eq!(r.st.touch.scroll, 0.0);
        // Without anything to scroll, every swipe pans.
        let mut r = Rig::phone(1);
        r.doc.view = (40.0, 50.0);
        assert_eq!(r.st.touch.over, 0.0);
        r.swipe(SPOT, vec2(-60.0, 90.0));
        assert!(r.doc.view.0 > 40.5);
    }

    #[test]
    fn a_swipe_on_a_y_axis_moves_only_that_axis() {
        // With plots to scroll and without.
        for plots in [8, 1] {
            let mut r = Rig::phone(plots);
            let (view, y) = (r.doc.view, r.y());
            r.swipe(pos2(20.0, SPOT.y), vec2(10.0, 40.0));
            r.frames(60);
            let moved = r.y();
            assert!(moved.0 > y.0 && near((moved.0 - y.0, moved.1 - y.0), (moved.1 - y.1, moved.1 - y.0)), "{moved:?}");
            assert!(r.doc.view == view && r.st.touch.scroll == 0.0);
            assert!(r.doc.plots.iter().skip(1).all(|p| !p.axes[0].manual));
        }
    }

    #[test]
    fn two_fingers_zoom_x_or_y_around_them() {
        let mut r = Rig::phone(2);
        let (full, y) = (r.doc.full_view(), r.y());
        r.pinch(SPOT, vec2(30.0, 5.0), vec2(90.0, 5.0));
        let view = r.doc.view;
        let times = (full.1 - full.0) / (view.1 - view.0);
        assert!((2.7..3.3).contains(&times) && view.0 > full.0 && view.1 < full.1, "{view:?}");
        assert!(near(r.y(), y) && r.st.row.is_none());
        // One above the other, they zoom y. Then a finger can move it, too.
        let mut r = Rig::phone(2);
        r.pinch(SPOT, vec2(3.0, 20.0), vec2(3.0, 40.0));
        assert!(r.doc.view == full && r.doc.plots[0].axes[0].manual && !r.doc.plots[1].axes[0].manual);
        let zoomed = r.y();
        assert!(zoomed.1 - zoomed.0 < (y.1 - y.0) * 0.6);
        r.swipe(SPOT, vec2(0.0, 40.0));
        assert!(r.y().0 > zoomed.0);
        // The next tap works again.
        r.tap(SPOT);
        r.frames(2);
        assert!(r.st.row.is_some());
    }

    #[test]
    fn plots_keep_a_height_for_fingers() {
        let r = Rig::phone(8);
        let full = Rect::from_min_size(Pos2::ZERO, PHONE);
        let fit = Fit { folded: true, compact: true, touch: true, ..Fit::default() };
        let rects = arrange(&r.doc, full, 40.0, 380.0, fit, |v| v);
        assert!(rects.len() > 7 && rects.iter().all(|r| r.lines.height() > TOUCHED - 1.0));
        assert!(rects.windows(2).all(|r| r[0].area.bottom() < r[1].header.top()));
    }

    #[test]
    fn folded_names_leave_room_for_the_plots() {
        let r = Rig::new();
        let full = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0));
        let arrange =
            |folded, strip| arrange(&r.doc, full, 60.0, 950.0, Fit { folded, strip, ..Fit::default() }, |v| v);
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
    fn a_legend_takes_no_height_and_reacts() {
        let mut r = Rig::new();
        (r.folded, r.legend, r.tooltip) = (true, true, true);
        r.frames(2);
        let full = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 800.0));
        let fit = Fit { folded: true, legend: true, ..Fit::default() };
        assert!(arrange(&r.doc, full, 60.0, 950.0, fit, |v| v).iter().all(|r| r.header.height() == HEADER));
        // The plot reacts beside the legend, and the names on it.
        r.frame(vec![Event::PointerMoved(PLOT)]);
        r.frames(1);
        assert!(r.st.row.is_some() && r.cursor == CursorIcon::Crosshair);
        let mut spots = (20..200).step_by(4).flat_map(|y| (60..200).step_by(8).map(move |x| pos2(x as f32, y as f32)));
        let name = spots.find(|at| {
            r.frame(vec![Event::PointerMoved(*at)]);
            r.frames(1);
            r.cursor == CursorIcon::PointingHand && r.st.focus.is_some()
        });
        let name = name.expect("a name in the plot") + vec2(24.0, 4.0);
        r.button(name, PointerButton::Primary, true);
        r.button(name, PointerButton::Primary, false);
        r.frames(2);
        assert!(!r.st.names.is_idle());
        // There is room for it on a phone, too.
        let mut r = Rig::phone(3);
        r.legend = true;
        r.tap(SPOT + vec2(0.0, 60.0));
        r.frames(60);
        assert!(r.st.row.is_some());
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
