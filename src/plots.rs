//! The stacked plots: layout, pan and zoom, painting and the cursor readout.

use crate::{
    axis,
    config::{Side, Style},
    doc::{Channel, Doc, Range, XAxis},
    draw::{self, Span, XMap},
    gpu::{Block, Fill, Gpu, Line, Scene},
    layout::{Layout, Metrics, medium},
    names,
    theme::Theme,
};
use eframe::{
    egui::{
        self, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Pos2, Rect, Response, Sense, Stroke, StrokeKind,
        Ui, pos2, vec2,
    },
    egui_glow,
};
use std::{
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    sync::{Arc, Mutex},
};

const FONT: f32 = 11.5;
/// Room for the names of events above the plots.
const STRIP: f32 = 21.0;
/// The longest name of a lane left of the plots.
const LANE_NAME: f32 = 110.0;

/// What the pointer acts on.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Target {
    Plot(usize),
    Y(usize, Side),
    X,
}

/// Per-document view state that is not worth saving.
#[derive(Default)]
pub struct PlotState {
    zoom_box: Option<(Target, Pos2)>,
    /// Row under the cursor; its values stand next to the names.
    pub row: Option<usize>,
    /// Channel to emphasise in the next frame, set while hovering its name.
    pub focus: Option<usize>,
    /// Width of the widest label of the left and the right axes in the last frame.
    ticks: [f32; 2],
    pub names: names::State,
    scenes: HashMap<usize, Arc<Scene>>,
}

pub struct Env<'a> {
    pub theme: &'a Theme,
    pub gpu: &'a Arc<Mutex<Gpu>>,
    pub fit_y: bool,
    pub layout: Layout,
    /// Distinguishes the textures of several open files.
    pub doc_id: u64,
}

pub struct PlotRects {
    pub header: Rect,
    /// Lines and lanes together.
    pub area: Rect,
    /// Lines only.
    pub lines: Rect,
    /// Channel, number of its lane, and where that is.
    pub lanes: Vec<(usize, usize, Rect)>,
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
    if c.style == Style::Bits {
        return format!("0x{:X}", v as i64);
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

pub fn bit_label(c: &Channel, bit: u8) -> String {
    match c.bits.get(&bit) {
        Some(name) if !name.is_empty() => name.clone(),
        _ => format!("{} · bit {bit}", c.name),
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

pub fn reset(doc: &mut Doc) {
    doc.view = doc.full_view();
    doc.plots.iter_mut().flat_map(|p| &mut p.axes).for_each(|a| a.manual = false);
}

/// `column` is the width of the names, which can be dragged.
pub fn show(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, env: &Env, column: &mut f32) {
    let ppp = ui.pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let all = ui.available_rect_before_wrap();
    ui.allocate_rect(all, Sense::hover());
    let mut m = env.layout.metrics();
    // Long labels widen the margins, in steps so that the plots stay put while zooming.
    let widen = |margin: f32, label: f32| margin.max(((label + 16.0) / 8.0).ceil() * 8.0);
    let ticks = std::mem::take(&mut st.ticks);
    (m.left, m.right) = (widen(m.left, ticks[0]), widen(m.right, ticks[1]));
    let full = Rect::from_min_max(all.min + vec2(m.pad, 6.0), all.max - vec2(m.pad, m.pad));
    let names = if m.column { column.clamp(150.0, (all.width() * 0.4).max(150.0)).round() } else { 0.0 };
    if m.cards && full.height() / (doc.plots.len() as f32) < 190.0 {
        m.header = names::COMPACT;
    }
    st.names.beside = full.left() + names;
    let has_right = doc.channels.iter().any(|c| c.shown().is_some() && c.side == Side::Right && c.style.on_axis());
    let has_events = doc.channels.iter().any(|c| c.style == Style::Events && c.shown().is_some());
    let left = if m.column { m.left } else { m.left.max(lane_names(doc, ui)) };
    let x0 = snap(full.left() + names + left);
    let x1 = snap(full.right() - if has_right { m.right } else { m.margin }).max(x0 + 40.0);
    let strip = if has_events && !m.cards { STRIP } else { 0.0 };
    let body = Rect::from_min_max(full.min + vec2(names, strip), full.max);
    let rects = arrange(doc, body, x0, x1, &m, snap);
    let x_axis = Rect::from_min_max(pos2(x0, full.bottom() - m.x_axis), pos2(x1, full.bottom()));
    paint_cards(ui, env, &m, &rects, body.with_min_y(full.top()), full);

    let hover = interact(doc, st, ui, env, &rects, x_axis);

    let width = ((x1 - x0) * ppp).round() as u32;
    let Some(x) = &doc.x else { return };
    let values = x.values.clone();
    let map = XMap::new(&values, doc.view, width, x.sorted);
    for p in 0..doc.plots.len() {
        for side in [Side::Left, Side::Right] {
            if env.fit_y {
                let rows = (map.first, map.last);
                doc.plots[p].axes[side as usize].view = doc.fitted(p, side, x_sorted(doc).then_some(rows));
            } else if !doc.plots[p].axes[side as usize].manual {
                doc.plots[p].axes[side as usize].view = doc.fitted(p, side, None);
            }
        }
    }

    let cursor = hover.filter(|(t, _)| !matches!(t, Target::Y(..)));
    st.row = cursor.and_then(|(_, pos)| nearest_row(doc, &map, &rects, pos, x0, ppp));
    for (p, r) in rects.iter().enumerate() {
        paint_plot(doc, st, ui, env, p, r, &map, ppp);
    }
    if st.ticks != ticks {
        ui.ctx().request_repaint();
    }
    let focus = st.focus.take();
    // A pill with the time covers labels of the x axis, except where the readout has the time.
    let pill = st.row.filter(|_| !m.framed).zip(doc.x.as_ref()).map(|(row, x)| {
        let half = time_text(ui.painter(), x, map.x[row], Color32::WHITE).size().x / 2.0 + 7.0;
        (x0 + map.px(map.x[row]) as f32 / ppp, half)
    });
    paint_x_axis(doc, ui, env, &rects, x_axis, full, pill);
    paint_events(doc, st, ui, env, &rects, &map, ppp);

    // Names come after the plots, since they react to the pointer first.
    let rest = x_sorted(doc).then(|| map.nearest(map.width)).flatten();
    for (p, r) in rects.iter().enumerate() {
        match env.layout {
            Layout::Tracks => {
                let x = egui::Rangef::new(full.left(), full.left() + names - 10.0);
                names::track(doc, st, ui, env.theme, p, r, x);
            }
            Layout::Paper => names::legend(doc, st, ui, env.theme, p, r),
            Layout::Instrument => names::readouts(doc, st, ui, env.theme, p, r, rest),
        }
    }
    if m.column {
        let foot = Rect::from_min_size(pos2(full.left() + 4.0, full.bottom() - 32.0), vec2(names - 14.0, 26.0));
        names::foot(doc, st, ui, env.theme, foot);
        let edge = Rect::from_x_y_ranges(full.left() + names - 8.0..=full.left() + names, full.y_range());
        let r = ui.interact(edge, Id::unique("column"), Sense::drag()).on_hover_cursor(CursorIcon::ResizeHorizontal);
        if let Some(at) = r.interact_pointer_pos().filter(|_| r.dragged()) {
            *column = at.x - full.left() + 4.0;
        }
    }
    let bands: Vec<Rect> = rects
        .iter()
        .map(|r| Rect::from_min_max(pos2(full.left(), r.header.top()), pos2(full.right(), r.area.bottom())))
        .collect();
    let below = Rect::from_min_max(pos2(full.left(), full.bottom() - m.x_axis), full.max);
    names::drop_target(doc, ui, env.theme, &bands, below);
    names::editor(doc, &mut st.names, ui, env.theme, env.layout);
    if st.focus != focus {
        ui.ctx().request_repaint();
    }

    paint_zoom_box(st, ui, env, &rects, x_axis);
    // The names may have changed the channels, and with them the lanes.
    if let Some((Target::Plot(p), pos)) = hover
        && st.zoom_box.is_none()
        && p < doc.plots.len()
        && rects.len() == doc.plots.len()
    {
        paint_cursor(doc, st, ui, env, &rects, p, pos, &map, ppp);
    }
}

/// Room for the names of lanes left of the plots.
fn lane_names(doc: &Doc, ui: &Ui) -> f32 {
    let mut widest = 0.0f32;
    for c in doc.channels.iter().filter(|c| c.plot.is_some() && c.style != Style::Events) {
        for l in c.shown().iter().flat_map(|s| &s.lanes) {
            let name = l.bit.map_or_else(|| c.name.clone(), |b| bit_label(c, b));
            let text = ui.painter().layout_no_wrap(name, FontId::proportional(FONT), Color32::WHITE);
            widest = widest.max(text.size().x);
        }
    }
    (widest + 20.0).min(LANE_NAME + 20.0)
}

/// What lies below the plots: one panel for all, or a card for each.
fn paint_cards(ui: &Ui, env: &Env, m: &Metrics, rects: &[PlotRects], panel: Rect, full: Rect) {
    let t = env.layout.tones(env.theme);
    let edge = Stroke::new(1.0, t.edge);
    let color = Color32::from_black_alpha(if env.theme.dark { 48 } else { 16 });
    let shadow = egui::epaint::Shadow { offset: [0, 2], blur: 14, spread: 0, color };
    let card = |r: Rect| {
        ui.painter().add(shadow.as_shape(r, m.radius));
        ui.painter().rect(r, m.radius, t.plot, edge, StrokeKind::Inside);
    };
    if m.column {
        card(panel);
        for w in rects.windows(2) {
            let y = ((w[0].area.bottom() + w[1].area.top()) / 2.0).round();
            ui.painter().hline(full.x_range(), y, edge);
        }
    } else if m.cards {
        rects.iter().for_each(|r| card(Rect::from_min_max(r.header.min, pos2(full.right(), r.area.bottom() + 12.0))));
    }
}

fn x_sorted(doc: &Doc) -> bool {
    doc.x.as_ref().is_some_and(|x| x.sorted)
}

fn arrange(doc: &Doc, full: Rect, x0: f32, x1: f32, m: &Metrics, snap: impl Fn(f32) -> f32) -> Vec<PlotRects> {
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
    let lane_count: usize = lanes.iter().map(Vec::len).sum();
    let room = full.height() - m.x_axis - m.header * doc.plots.len() as f32 - m.gap * (doc.plots.len() as f32 - 1.0);
    // Many lanes shrink before they squeeze out the lines.
    let lane = m.lane.min(room * 0.6 / lane_count.max(1) as f32).max(3.0);
    let weight: f32 = doc.plots.iter().zip(&has_lines).filter(|(_, l)| **l).map(|(p, _)| p.height).sum();
    let free = (room - lane * lane_count as f32).max(40.0);
    let mut y = full.top();
    let mut out = Vec::new();
    for (p, plot) in doc.plots.iter().enumerate() {
        let header = Rect::from_min_max(pos2(full.left(), y), pos2(full.right(), y + m.header));
        let top = snap(y + m.header);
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
            header,
            area: Rect::from_min_max(pos2(x0, top), pos2(x1, bottom)),
            lines: Rect::from_min_max(pos2(x0, top), pos2(x1, line_bottom)),
            lanes,
        });
        y = bottom + m.gap;
    }
    out
}

// ---------------------------------------------------------------- input

fn interact(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    env: &Env,
    rects: &[PlotRects],
    x_axis: Rect,
) -> Option<(Target, Pos2)> {
    let base = Id::unique(("plots", env.doc_id));
    let mut areas = vec![(Target::X, x_axis)];
    for (p, r) in rects.iter().enumerate() {
        areas.push((Target::Plot(p), r.area));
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
        act(doc, st, ui, env, rects, x_axis, target, &r);
        if let Some(pos) = r.hover_pos().filter(|p| rect.contains(*p)) {
            hover = Some((target, pos));
        }
        r.on_hover_cursor(match target {
            Target::Plot(_) => CursorIcon::Crosshair,
            Target::X => CursorIcon::ResizeHorizontal,
            Target::Y(..) => CursorIcon::ResizeVertical,
        });
    }
    hover
}

#[allow(clippy::too_many_arguments)]
fn act(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    env: &Env,
    rects: &[PlotRects],
    x_axis: Rect,
    target: Target,
    r: &Response,
) {
    let (shift, scroll, pinch) = ui.input(|i| (i.modifiers.shift, i.smooth_scroll_delta(), i.zoom_delta()));
    // The axes a gesture on this target moves. Shift limits it to x.
    let moves_x = !matches!(target, Target::Y(..));
    let y_axes: Vec<(usize, Side)> = match target {
        Target::Plot(p) => vec![(p, Side::Left), (p, Side::Right)],
        Target::Y(p, side) => vec![(p, side)],
        Target::X => Vec::new(),
    };
    let y_axes = |only_x: bool| if only_x || env.fit_y { &[][..] } else { &y_axes[..] };

    if r.double_clicked() {
        if moves_x {
            doc.view = doc.full_view();
        }
        y_axes(false).iter().for_each(|(p, s)| doc.plots[*p].axes[*s as usize].manual = false);
        return;
    }
    if r.dragged_by(egui::PointerButton::Primary) {
        let d = r.drag_delta();
        if moves_x && d.x != 0.0 {
            let by = d.x as f64 / x_axis.width() as f64 * (doc.view.1 - doc.view.0);
            doc.view = limit_x(doc, (doc.view.0 - by, doc.view.1 - by));
        }
        if d.y != 0.0 {
            for (p, s) in y_axes(false) {
                let a = &mut doc.plots[*p].axes[*s as usize];
                let by = d.y as f64 / rects[*p].lines.height().max(1.0) as f64 * (a.view.1 - a.view.0);
                a.view = (a.view.0 + by, a.view.1 + by);
                a.manual = true;
            }
        }
    }

    if r.drag_started_by(egui::PointerButton::Secondary) {
        let origin = ui.input(|i| i.pointer.press_origin());
        st.zoom_box = origin.map(|o| (target, o));
    }
    if r.drag_stopped_by(egui::PointerButton::Secondary)
        && let Some((t, from)) = st.zoom_box.take()
        && let Some(to) = r.interact_pointer_pos().or_else(|| ui.input(|i| i.pointer.latest_pos()))
        && t == target
    {
        let b = Rect::from_two_pos(from, to);
        if moves_x && b.width() > 4.0 {
            let at = |x: f32| lerp(doc.view, ((x - x_axis.left()) / x_axis.width()).clamp(0.0, 1.0) as f64);
            doc.view = limit_x(doc, (at(b.left()), at(b.right())));
        }
        if b.height() > 4.0 {
            for (p, s) in y_axes(shift) {
                let lines = rects[*p].lines;
                let a = &mut doc.plots[*p].axes[*s as usize];
                let at = |y: f32| lerp(a.view, ((lines.bottom() - y) / lines.height()).clamp(0.0, 1.0) as f64);
                let (lo, hi) = (at(b.bottom()), at(b.top()));
                if hi > lo {
                    a.view = (lo, hi);
                    a.manual = true;
                }
            }
        }
    }

    let Some(pos) = r.hover_pos().filter(|p| r.rect.contains(*p)) else { return };
    // With shift held, the system may report vertical scrolling as horizontal.
    let turn = if shift { scroll.x + scroll.y } else { scroll.y };
    let factor = (-turn as f64 * 0.0035).exp() / pinch as f64;
    if factor != 1.0 {
        if moves_x {
            let at = unlerp((x_axis.left() as f64, x_axis.right() as f64), pos.x as f64);
            doc.view = limit_x(doc, zoom(doc.view, at, factor));
        }
        for (p, s) in y_axes(shift) {
            let lines = rects[*p].lines;
            let at = ((lines.bottom() - pos.y) / lines.height().max(1.0)).clamp(0.0, 1.0) as f64;
            let a = &mut doc.plots[*p].axes[*s as usize];
            let v = zoom(a.view, at, factor);
            if (1e-12..1e15).contains(&(v.1 - v.0)) {
                a.view = v;
                a.manual = true;
            }
        }
    }
    if !shift && moves_x && scroll.x != 0.0 {
        let by = scroll.x as f64 / x_axis.width() as f64 * (doc.view.1 - doc.view.0);
        doc.view = limit_x(doc, (doc.view.0 - by, doc.view.1 - by));
    }
}

/// The sample next to the pointer. On curves (unsorted x) distance counts in both directions.
fn nearest_row(doc: &Doc, map: &XMap, rects: &[PlotRects], pos: Pos2, x0: f32, ppp: f32) -> Option<usize> {
    let px = ((pos.x - x0) * ppp) as f64;
    if x_sorted(doc) {
        return map.nearest(px);
    }
    let (p, r) = rects.iter().enumerate().find(|(_, r)| r.lines.contains(pos))?;
    let mut best = (f64::INFINITY, None);
    for c in doc.channels.iter().filter(|c| c.on(p) && c.style.on_axis()) {
        let Some(cache) = c.shown() else { continue };
        let view = doc.plots[p].axes[c.side as usize].view;
        let scale = r.lines.height() as f64 / (view.1 - view.0);
        let dy = (pos.y - r.lines.top()) as f64;
        for (i, v) in cache.series.values.iter().enumerate() {
            let d = ((map.px(map.x[i]) - px) / ppp as f64).hypot((view.1 - v) * scale - dy);
            if d < best.0 {
                best = (d, Some(i));
            }
        }
    }
    best.1
}

// ---------------------------------------------------------------- painting

fn axis_label(doc: &Doc, p: usize, side: Side) -> String {
    if let Some(l) = &doc.plots[p].axes[side as usize].label {
        return l.clone();
    }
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
    let (m, t) = (env.layout.metrics(), env.layout.tones(theme));
    if m.framed {
        painter.rect_filled(r.area, m.radius, t.plot);
    }
    let grid = Stroke::new(1.0, t.grid);
    let line_x = |x: f32| (x * ppp).floor() / ppp + 0.5 / ppp;

    let kind = doc.x.as_ref().unwrap().kind;
    for tick in axis::x_ticks(kind, doc.view.0, doc.view.1, r.area.width() as f64 / 90.0) {
        let x = r.area.left() + unlerp(doc.view, tick.at) as f32 * r.area.width();
        if !m.cards && (r.area.left() + 4.0..r.area.right() - 4.0).contains(&x) {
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
            let tick_ink = ink.filter(|_| !m.framed).unwrap_or(t.tick);
            let (unit_x, unit_align) = match side {
                Side::Left => (r.area.left() - 9.0, Align2::RIGHT_CENTER),
                Side::Right => (r.area.right() + 9.0, Align2::LEFT_CENTER),
            };
            let unit = axis_label(doc, p, side);
            // The readouts of cards have the unit already.
            let has_unit = !unit.is_empty() && !m.cards;
            if has_unit {
                let y = r.lines.top() + 7.0;
                painter.text(pos2(unit_x, y), unit_align, unit, medium(FONT), ink.unwrap_or(t.tick));
            }
            for tick in axis::number_ticks(view.0, view.1, (r.lines.height() as f64 / 31.0).max(2.0)) {
                let y = r.lines.bottom() - unlerp(view, tick.at) as f32 * r.lines.height();
                if lines && y < r.lines.bottom() - 2.0 && y > r.lines.top() + 2.0 {
                    let s = if tick.at == 0.0 { Stroke::new(1.0, t.zero) } else { grid };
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
            if !m.column {
                let name = bit.map_or_else(|| c.name.clone(), |b| bit_label(c, b));
                let g = names::cut(ui, name, font.clone(), theme.subtext, LANE_NAME);
                let at = pos2(lane.left() - 9.0 - g.size().x, lane.center().y - g.size().y / 2.0);
                let rect = Rect::from_min_size(at, g.size()).expand2(vec2(5.0, 1.0));
                if names::react(doc, st, ui, rect, None, ("lane", i, bit), *i) {
                    painter.rect_filled(rect, 4.0, t.edge);
                }
                painter.galley(at, g, theme.subtext);
            }
            for label in labels.iter().filter(|l| l.lane == n) {
                let from = (lane.left() + label.from).max(lane.left());
                let room = (lane.left() + label.to).min(lane.right()) - from - 10.0;
                let text = painter.layout_no_wrap(label.text.clone(), medium(font.size - 0.5), label.ink);
                // A long text may be cut, but not to a few letters.
                if room > text.size().x.min(70.0) {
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
    if m.framed {
        painter.rect_stroke(r.area, m.radius, Stroke::new(1.0, t.edge), StrokeKind::Outside);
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
    (doc.revision, size, line_height, focus, std::ptr::from_ref(env.theme) as usize, env.layout).hash(&mut h);
    let key = h.finish();

    let m = env.layout.metrics();
    let dim = |i: usize| if focus.is_some_and(|f| f != i) { 0.22 } else { 1.0 };
    let mut labels = Vec::new();
    let (mut rest, mut blocks) = (Vec::new(), Vec::new());
    for (n, (i, k, rect)) in r.lanes.iter().enumerate() {
        let c = &doc.channels[*i];
        let Some(cache) = c.shown() else { continue };
        let lane = &cache.lanes[*k];
        let (top, bottom) = ((rect.top() - r.area.top()) * ppp, (rect.bottom() - r.area.top()) * ppp);
        let text = doc.is_text(c);
        let pad = (bottom - top) * if lane.bit.is_some() { m.bit_pad } else { 0.1 };
        let dark = env.theme.dark;
        let two_state = lane.bit.is_some() || cache.states.iter().all(|v| *v == 0.0 || *v == 1.0);
        for Span { from, to, value } in draw::spans(map, &lane.runs) {
            // Zero is the resting state of codes and switches.
            let resting = value == Some(0.0) && (two_state || !text);
            let (color, alpha): (Color32, f32) = match value {
                _ if resting => (env.theme.surface1, if dark { 0.22 } else { 0.25 }),
                None => (theme_ink(env.theme, c), 0.7),
                Some(_) if two_state => (theme_ink(env.theme, c), if m.cards { 0.95 } else { 0.7 }),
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
            if let Some(v) = value.filter(|_| b - a > 20.0 * ppp && lane.bit.is_none()) {
                let label = doc.label(c, v).map(str::to_owned);
                if let Some(text) = label.or_else(|| (!two_state && !resting).then(|| format!("{v}"))) {
                    let ink = if resting { env.theme.subtext } else { env.theme.text };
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
    let mut scene = Scene {
        key,
        size,
        line_height,
        blocks: rest,
        radius: if m.framed { m.radius * ppp } else { 0.0 },
        ..Default::default()
    };
    let markers = map.sparse_samples(9.0 * ppp as f64);
    let mut order: Vec<usize> = (0..doc.channels.len()).filter(|i| doc.channels[*i].on(p)).collect();
    // The emphasised line goes on top.
    order.sort_by_key(|i| focus == Some(*i));
    let mut dense = 0;
    let lines =
        order.iter().filter(|i| doc.channels[**i].style.on_axis() && doc.channels[**i].shown().is_some()).count();
    for i in order {
        let c = &doc.channels[i];
        let Some(cache) = c.shown().filter(|_| c.style.on_axis()) else { continue };
        let view = doc.plots[p].axes[c.side as usize].view;
        let mut color = fill(theme_ink(env.theme, c), 1.0);
        color[3] = dim(i);
        let from = scene.points.len();
        draw::line(&mut scene.points, map, &cache.series, view, line_height as f64, c.style == Style::Step);
        let half_width = m.half_width * if focus == Some(i) { 1.4 } else { 1.0 } * ppp;
        let strength = if doc.x.as_ref().is_some_and(|x| x.sorted) {
            draw::fade(&mut scene.points[from..], map.width, 2.0 * half_width, ppp)
        } else {
            1.0
        };
        let points = from..scene.points.len();
        if m.cards && x_sorted(doc) {
            let [r, g, b, a] = color;
            // The areas of many lines would add up to a haze.
            let depth = if env.theme.dark { 0.22 } else { 0.16 } * (3.0 / lines as f32).min(1.0).powi(2);
            scene.fills.push(Fill { points: points.clone(), color: [r, g, b, a * depth] });
            if env.theme.dark {
                let glow = Line {
                    points: points.clone(),
                    color: [r, g, b, a * 0.35],
                    half_width: 7.0 * ppp,
                    softness: 7.0 * ppp,
                };
                scene.lines.insert(0, glow);
                dense += 1;
            }
        }
        let line = Line { points, color, half_width, softness: 1.0 };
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
            scene.lines.push(Line { points: from..scene.points.len(), color, half_width: 2.4 * ppp, softness: 1.0 });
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
fn time_text(painter: &egui::Painter, x: &XAxis, at: f64, ink: Color32) -> std::sync::Arc<egui::Galley> {
    let text = axis::x_value(x.kind, at, x.step);
    let time = text.rsplit_once(' ').map_or(text.as_str(), |t| t.1);
    painter.layout_no_wrap(time.to_owned(), medium(12.0), ink)
}

/// `pill` is the center and half the width of the time at the cursor, which stands in place of the labels.
fn paint_x_axis(doc: &Doc, ui: &Ui, env: &Env, rects: &[PlotRects], r: Rect, full: Rect, pill: Option<(f32, f32)>) {
    let Some(x) = &doc.x else { return };
    let (theme, m) = (env.theme, env.layout.metrics());
    let painter = ui.painter();
    let font = FontId::proportional(FONT);
    let bottom = rects.last().map_or(r.top(), |p| p.area.bottom());
    let mut free = f32::NEG_INFINITY;
    for t in axis::x_ticks(x.kind, doc.view.0, doc.view.1, r.width() as f64 / 90.0) {
        let at = r.left() + unlerp(doc.view, t.at) as f32 * r.width();
        let label = painter.layout_no_wrap(t.label, font.clone(), theme.subtext);
        let half_label = label.size().x / 2.0;
        if pill.is_none_or(|(x, half)| (x - at).abs() > half + half_label + 6.0) {
            painter.galley(pos2(at - half_label, bottom + m.x_label), label, theme.subtext);
        }
        if let Some(sub) = t.sub {
            let text = painter.layout_no_wrap(sub, font.clone(), theme.overlay);
            let left = (at - text.size().x / 2.0).clamp(full.left() + 4.0, full.right() - text.size().x - 4.0);
            let under_pill = |(x, half): (f32, f32)| left < x + half + 6.0 && left + text.size().x > x - half - 6.0;
            if left > free && !(m.cards && pill.is_some_and(under_pill)) {
                free = left + text.size().x + 8.0;
                painter.galley(pos2(left, bottom + m.x_label + 15.0), text, theme.overlay);
            }
        }
    }
    if x.kind == axis::XKind::Number {
        let unit = if x.unit.is_empty() { String::new() } else { format!(" ({})", x.unit) };
        let at = pos2(r.center().x, bottom + m.x_label + 15.0);
        painter.text(at, Align2::CENTER_TOP, format!("{}{unit}", x.name), font, theme.overlay);
    }
}

/// Dashed lines through all plots, with a tag above the first or, on cards, at its top.
fn paint_events(doc: &mut Doc, st: &mut PlotState, ui: &Ui, env: &Env, rects: &[PlotRects], map: &XMap, ppp: f32) {
    let (theme, t) = (env.theme, env.layout.tones(env.theme));
    let above = !env.layout.metrics().cards;
    let painter = ui.painter();
    for i in 0..doc.channels.len() {
        let c = &doc.channels[i];
        let Some(cache) = c.shown().filter(|_| c.style == Style::Events).cloned() else { continue };
        let events = draw::events(map, &cache.lanes[0].runs);
        let color = theme.ink(c.ink);
        let faint = if events.len() > 200 { 0.25 } else { 0.7 };
        for (p, r) in rects.iter().enumerate() {
            // The line reaches up to its tag.
            let top = if p == 0 && above { r.area.top() - 5.0 } else { r.area.top() };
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
            let tag = if above {
                Rect::from_min_size(pos2(x - 1.0, top.area.top() - 22.0), size)
            } else {
                Rect::from_min_size(pos2(x, top.area.top()), size)
            };
            let under = if above && !env.layout.metrics().column { t.window } else { t.plot };
            let hovered = names::react(doc, st, ui, tag, None, ("event", i, n), i);
            painter.rect_filled(tag, 4.0, under.lerp_to_gamma(color, if hovered { 0.3 } else { 0.18 }));
            painter.with_clip_rect(tag).galley(tag.min + vec2(6.0, (17.0 - text.size().y) / 2.0), text, ink);
        }
    }
}

fn paint_zoom_box(st: &PlotState, ui: &Ui, env: &Env, rects: &[PlotRects], x_axis: Rect) {
    let Some((target, from)) = st.zoom_box else { return };
    let Some(to) = ui.input(|i| i.pointer.latest_pos()) else { return };
    let only_x = ui.input(|i| i.modifiers.shift) || env.fit_y;
    let mut b = Rect::from_two_pos(from, to);
    let accent = env.theme.accent();
    let mut boxes = Vec::new();
    match target {
        Target::Plot(p) if !only_x => boxes.push(b.intersect(rects[p].area)),
        // An x range applies to all plots, so show it on all of them.
        Target::Plot(_) | Target::X => {
            b = b
                .intersect(Rect::everything_right_of(x_axis.left()))
                .intersect(Rect::everything_left_of(x_axis.right()));
            boxes.extend(rects.iter().map(|r| Rect::from_x_y_ranges(b.x_range(), r.area.y_range())));
        }
        Target::Y(p, _) => {
            boxes.push(Rect::from_x_y_ranges(rects[p].lines.x_range(), b.y_range()).intersect(rects[p].lines))
        }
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

#[allow(clippy::too_many_arguments)]
fn paint_cursor(
    doc: &Doc,
    st: &PlotState,
    ui: &Ui,
    env: &Env,
    rects: &[PlotRects],
    p: usize,
    pos: Pos2,
    map: &XMap,
    ppp: f32,
) {
    let (Some(row), Some(x)) = (st.row, &doc.x) else { return };
    let (theme, m, t) = (env.theme, env.layout.metrics(), env.layout.tones(env.theme));
    let painter = ui.painter();
    let at = map.x[row];
    let sx = rects[p].area.left() + map.px(at) as f32 / ppp;
    let on_screen = rects[p].area.x_range().expand(1.0).contains(sx);
    if on_screen {
        for r in rects {
            painter.vline(sx, r.area.y_range(), Stroke::new(1.0, theme.overlay.gamma_multiply(0.8)));
        }
    }

    // Dots on every line; the one next to the pointer is emphasised in the readout.
    let mut closest = (24.0, None);
    for (q, r) in rects.iter().enumerate() {
        for (i, c) in doc.channels.iter().enumerate().filter(|(_, c)| c.on(q)) {
            if c.shown().is_none() {
                continue;
            }
            if let Some((_, _, lane)) = r.lanes.iter().find(|(l, _, rect)| *l == i && rect.y_range().contains(pos.y)) {
                if q == p && lane.contains(pos) {
                    closest = (0.0, Some(i));
                }
                continue;
            }
            let v = c.at(row);
            if !c.style.on_axis() || v.is_nan() {
                continue;
            }
            let view = doc.plots[q].axes[c.side as usize].view;
            let y = r.lines.bottom() - unlerp(view, v) as f32 * r.lines.height();
            if on_screen && r.lines.y_range().contains(y) {
                painter.circle(pos2(sx, y), 4.5, theme.ink(c.ink), Stroke::new(2.0, t.plot));
            }
            let d = (y - pos.y).abs();
            if q == p && d < closest.0 {
                closest = (d, Some(i));
            }
        }
    }

    if !m.framed {
        // The values stand next to the names, so only the time is needed here.
        let ink = if theme.dark { theme.crust } else { Color32::WHITE };
        let text = time_text(painter, x, at, ink);
        let Some(last) = rects.last().filter(|_| on_screen) else { return };
        let center = pos2(sx, last.area.bottom() + m.x_label + 7.5);
        let pill = Rect::from_center_size(center, text.size() + vec2(14.0, 6.0));
        painter.rect_filled(pill, 6.0, theme.text);
        painter.galley(pill.center() - text.size() / 2.0, text, ink);
        return;
    }

    if !st.names.is_idle() {
        // The editor stands there.
        return;
    }
    struct Entry {
        ink: Option<Color32>,
        name: String,
        value: String,
        strong: bool,
    }
    let mut entries = Vec::new();
    for (i, c) in doc.channels.iter().enumerate().filter(|(_, c)| c.on(p) || c.style == Style::Events) {
        let Some(cache) = c.shown() else { continue };
        let v = c.at(row);
        if c.style == Style::Events && v.is_nan() {
            continue;
        }
        let strong = closest.1 == Some(i);
        let (ink, value) = (Some(theme.ink(c.ink)), describe(doc, c, v));
        entries.push(Entry { ink, name: c.name.clone(), value, strong });
        if c.style == Style::Bits && !v.is_nan() {
            let set = cache.lanes.iter().filter_map(|l| l.bit).filter(|b| v as i64 as u64 >> b & 1 == 1);
            for bit in set.take(12) {
                let name = c.bits.get(&bit).cloned().unwrap_or_else(|| format!("bit {bit}"));
                entries.push(Entry { ink: None, name, value: String::new(), strong });
            }
        }
    }
    let extra = entries.len().saturating_sub(28);
    entries.truncate(28);

    let font = FontId::proportional(12.0);
    let title = painter.layout_no_wrap(axis::x_value(x.kind, at, x.step), medium(12.0), theme.text);
    let color = |e: &Entry| if e.strong { theme.text } else { theme.subtext };
    let rows: Vec<_> = entries
        .iter()
        .map(|e| {
            let name = painter.layout(e.name.clone(), font.clone(), color(e), 260.0);
            let value = painter.layout(e.value.clone(), medium(12.0), theme.text, 260.0);
            let height = name.size().y.max(value.size().y) + 3.0;
            (e, name, value, height)
        })
        .collect();
    let names = rows.iter().map(|r| r.1.size().x).fold(0.0, f32::max);
    let values = rows.iter().map(|r| r.2.size().x).fold(0.0, f32::max);
    let width = (names + values + 34.0).max(title.size().x) + 20.0;
    let height = 34.0 + rows.iter().map(|r| r.3).sum::<f32>() + if extra > 0 { 16.0 } else { 0.0 };

    let screen = ui.ctx().content_rect().shrink(6.0);
    let mut min = pos + vec2(18.0, 14.0);
    if min.x + width > screen.right() {
        min.x = pos.x - width - 18.0;
    }
    min.y = min.y.min(screen.bottom() - height).max(screen.top());
    let card = Rect::from_min_size(min, vec2(width, height));
    let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::unique("readout")));
    painter.add(ui.visuals().popup_shadow.as_shape(card, CornerRadius::same(8)));
    painter.rect(card, 8.0, t.plot.gamma_multiply(0.97), Stroke::new(1.0, t.edge), StrokeKind::Inside);
    painter.galley(card.min + vec2(10.0, 7.0), title, theme.text);
    let mut y = card.top() + 28.0;
    for r in &rows {
        let (e, name, value, height) = r;
        if e.strong {
            let band = Rect::from_min_size(pos2(card.left() + 4.0, y - 1.5), vec2(width - 8.0, *height));
            painter.rect_filled(band, 4.0, t.grid);
        }
        if let Some(ink) = e.ink {
            let dot = Rect::from_min_size(pos2(card.left() + 10.0, y + 3.5), vec2(8.0, 8.0));
            painter.rect_filled(dot, 2.5, ink);
        }
        painter.galley(pos2(card.left() + 24.0, y), name.clone(), theme.subtext);
        painter.galley(pos2(card.right() - 10.0 - value.size().x, y), value.clone(), theme.subtext);
        y += height;
    }
    if extra > 0 {
        painter.text(pos2(card.left() + 24.0, y), Align2::LEFT_TOP, format!("+{extra} more"), font, theme.overlay);
    }
}
