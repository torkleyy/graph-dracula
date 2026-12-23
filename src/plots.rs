//! The stacked plots: layout, pan and zoom, painting and the cursor readout.

use crate::{
    axis,
    config::{Side, Style},
    doc::{Channel, Doc, Range},
    draw::{self, Span, XMap},
    gpu::{Block, Gpu, Line, Scene},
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

const LEFT: f32 = 62.0;
const RIGHT: f32 = 54.0;
const MARGIN: f32 = 14.0;
const HEADER: f32 = 24.0;
const X_AXIS: f32 = 38.0;
const LANE: f32 = 19.0;
const FONT: f32 = 11.5;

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
    /// Row under the cursor; the sidebar shows its values.
    pub row: Option<usize>,
    /// Channel to emphasise, set while hovering its name.
    pub focus: Option<usize>,
    scenes: HashMap<usize, Arc<Scene>>,
}

pub struct Env<'a> {
    pub theme: &'a Theme,
    pub gpu: &'a Arc<Mutex<Gpu>>,
    pub fit_y: bool,
    /// Distinguishes the textures of several open files.
    pub doc_id: u64,
}

struct PlotRects {
    header: Rect,
    /// Lines and lanes together.
    area: Rect,
    /// Lines only.
    lines: Rect,
    lanes: Vec<(usize, usize, Rect)>,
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

/// A value as shown in tooltips and the sidebar.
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

pub fn show(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, env: &Env) {
    let ppp = ui.pixels_per_point();
    let snap = |v: f32| (v * ppp).round() / ppp;
    let full = ui.available_rect_before_wrap();
    ui.allocate_rect(full, Sense::hover());
    let has_right = doc.channels.iter().any(|c| c.shown().is_some() && c.side == Side::Right && c.style.on_axis());
    let x0 = snap(full.left() + LEFT);
    let x1 = snap(full.right() - if has_right { RIGHT } else { MARGIN }).max(x0 + 40.0);
    let rects = arrange(doc, full, x0, x1, snap);
    let x_axis = Rect::from_min_max(pos2(x0, full.bottom() - X_AXIS), pos2(x1, full.bottom()));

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
    // The sidebar may have set the focus already in this frame.
    let hovered_row = st.focus.take();
    for (p, r) in rects.iter().enumerate() {
        header(doc, st, ui, env.theme, p, r, full);
    }
    st.focus = st.focus.or(hovered_row);
    for (p, r) in rects.iter().enumerate() {
        paint_plot(doc, st, ui, env, p, r, &map, ppp);
    }
    paint_x_axis(doc, ui, env.theme, &rects, x_axis, full);
    paint_events(doc, ui, env.theme, &rects, &map, ppp);
    paint_zoom_box(st, ui, env, &rects, x_axis);
    if let Some((Target::Plot(p), pos)) = hover
        && st.zoom_box.is_none()
    {
        paint_cursor(doc, st, ui, env.theme, &rects, p, pos, &map, ppp);
    }
}

fn x_sorted(doc: &Doc) -> bool {
    doc.x.as_ref().is_some_and(|x| x.sorted)
}

fn arrange(doc: &Doc, full: Rect, x0: f32, x1: f32, snap: impl Fn(f32) -> f32) -> Vec<PlotRects> {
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
    let room = full.height() - X_AXIS - HEADER * doc.plots.len() as f32;
    // Many lanes shrink before they squeeze out the lines.
    let lane = LANE.min(room * 0.6 / lane_count.max(1) as f32).max(3.0);
    let weight: f32 = doc.plots.iter().zip(&has_lines).filter(|(_, l)| **l).map(|(p, _)| p.height).sum();
    let free = (room - lane * lane_count as f32).max(40.0);
    let mut y = full.top();
    let mut out = Vec::new();
    for (p, plot) in doc.plots.iter().enumerate() {
        let header = Rect::from_min_max(pos2(full.left(), y), pos2(full.right(), y + HEADER));
        let top = snap(y + HEADER);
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
        y = bottom;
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
            if right.width() > MARGIN + 1.0 {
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

/// Axis labels and the legend. Clicking a name hides the channel.
fn header(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme, p: usize, r: &PlotRects, full: Rect) {
    let font = FontId::proportional(FONT);
    let y = r.header.center().y + 2.0;
    let axis_label = |side: Side| -> String {
        let a = &doc.plots[p].axes[side as usize];
        if let Some(l) = &a.label {
            return l.clone();
        }
        let mut units: Vec<&str> = Vec::new();
        for c in doc.channels.iter().filter(|c| c.on(p) && c.side == side && c.style.on_axis() && c.shown().is_some()) {
            if !units.contains(&c.unit.as_str()) && !c.unit.is_empty() {
                units.push(&c.unit);
            }
        }
        units.join(", ")
    };
    let painter = ui.painter().clone();
    let mut left = r.area.left() + 2.0;
    let mut right = r.area.right() - 2.0;
    if r.lines.height() > 0.0 {
        let label = painter.layout_no_wrap(axis_label(Side::Left), font.clone(), theme.subtext);
        let x = (r.area.left() - 8.0 - label.size().x).max(full.left() + 6.0);
        left = left.max(x + label.size().x + 10.0);
        painter.galley(pos2(x, y - label.size().y / 2.0), label, theme.subtext);
        let label = painter.layout_no_wrap(axis_label(Side::Right), font.clone(), theme.subtext);
        let x = (r.area.right() + 8.0).min(full.right() - 6.0 - label.size().x);
        right = right.min(x - 10.0);
        painter.galley(pos2(x, y - label.size().y / 2.0), label, theme.subtext);
    }

    let mut hidden = 0;
    let mut toggle = None;
    let members: Vec<usize> = (0..doc.channels.len()).filter(|i| doc.channels[*i].on(p)).collect();
    let (l, rr): (Vec<usize>, Vec<usize>) = members
        .into_iter()
        .filter(|i| doc.channels[*i].shown().is_some())
        .partition(|i| doc.channels[*i].side == Side::Left || !doc.channels[*i].style.on_axis());
    // Right-axis names are laid out from the right edge.
    for (i, from_right) in rr.into_iter().rev().map(|i| (i, true)).chain(l.into_iter().map(|i| (i, false))) {
        let c = &doc.channels[i];
        let text = painter.layout_no_wrap(c.name.clone(), font.clone(), theme.text);
        let w = text.size().x + 24.0;
        if right - left < w + 36.0 {
            hidden += 1;
            continue;
        }
        let x = if from_right { right - w } else { left };
        if from_right {
            right -= w
        } else {
            left += w
        }
        let chip = Rect::from_min_size(pos2(x, r.header.top() + 3.0), vec2(w, HEADER - 4.0));
        let response =
            ui.interact(chip, Id::unique(("chip", p, i)), Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
        if response.hovered() {
            painter.rect_filled(chip, 5.0, theme.surface0);
            st.focus = Some(i);
        }
        if response.clicked() {
            toggle = Some(i);
        }
        painter.line_segment(
            [pos2(chip.left() + 6.0, y), pos2(chip.left() + 15.0, y)],
            Stroke::new(3.0, theme.ink(c.ink)),
        );
        painter.galley(pos2(chip.left() + 19.0, y - text.size().y / 2.0), text, theme.text);
    }
    if hidden > 0 {
        painter.text(pos2(left + 4.0, y), Align2::LEFT_CENTER, format!("+{hidden}"), font, theme.overlay);
    }
    if let Some(i) = toggle {
        doc.channels[i].visible = false;
        doc.refresh();
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_plot(doc: &Doc, st: &mut PlotState, ui: &Ui, env: &Env, p: usize, r: &PlotRects, map: &XMap, ppp: f32) {
    let theme = env.theme;
    let painter = ui.painter().with_clip_rect(ui.clip_rect());
    painter.rect_filled(r.area, 0.0, theme.base);
    let grid = Stroke::new(1.0 / ppp, theme.surface0);
    let line_x = |x: f32| (x * ppp).floor() / ppp + 0.5 / ppp;

    let kind = doc.x.as_ref().unwrap().kind;
    for t in axis::x_ticks(kind, doc.view.0, doc.view.1, r.area.width() as f64 / 90.0) {
        let x = r.area.left() + unlerp(doc.view, t.at) as f32 * r.area.width();
        painter.vline(line_x(x), r.area.y_range(), grid);
    }
    if r.lines.height() > 8.0 {
        let used =
            |side| doc.channels.iter().any(|c| c.on(p) && c.side == side && c.style.on_axis() && c.shown().is_some());
        let both = [(Side::Left, used(Side::Left)), (Side::Right, used(Side::Right))];
        for (side, _) in both.into_iter().filter(|(_, used)| *used) {
            let view = doc.plots[p].axes[side as usize].view;
            // Only one axis draws grid lines; two sets would not line up.
            let lines = side == Side::Left || !both[0].1;
            for t in axis::number_ticks(view.0, view.1, (r.lines.height() as f64 / 34.0).max(2.0)) {
                let y = r.lines.bottom() - unlerp(view, t.at) as f32 * r.lines.height();
                if lines {
                    let s = if t.at == 0.0 { Stroke::new(1.0 / ppp, theme.surface2) } else { grid };
                    painter.hline(r.lines.x_range(), line_x(y), s);
                }
                let (x, align) = match side {
                    Side::Left => (r.area.left() - 8.0, Align2::RIGHT_CENTER),
                    Side::Right => (r.area.right() + 8.0, Align2::LEFT_CENTER),
                };
                // Labels at the very edge would collide with the neighbouring plot.
                let y = y.clamp(r.lines.top() + 4.0, r.lines.bottom() - 4.0);
                painter.text(pos2(x, y), align, t.label, FontId::proportional(FONT), theme.subtext);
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

    // Lane names stay at the left edge; block texts move with the data.
    let font = FontId::proportional((r.lanes.first().map_or(LANE, |l| l.2.height()) * 0.58).min(11.0));
    if font.size > 6.0 {
        for (n, (i, k, lane)) in r.lanes.iter().enumerate() {
            let c = &doc.channels[*i];
            let bit = c.shown().and_then(|s| s.lanes[*k].bit);
            let name = bit.map_or_else(|| c.name.clone(), |b| bit_label(c, b));
            let text = painter.layout_no_wrap(name, font.clone(), theme.subtext);
            let pill = Rect::from_min_size(
                pos2(lane.left() + 4.0, lane.center().y - text.size().y / 2.0),
                text.size() + vec2(8.0, 0.0),
            );
            for label in labels.iter().filter(|l| l.lane == n) {
                let from = (lane.left() + label.from).max(pill.right() + 4.0);
                let room = (lane.left() + label.to).min(lane.right()) - from - 10.0;
                let text = painter.layout_no_wrap(label.text.clone(), font.clone(), label.ink);
                // A long text may be cut, but not to a few letters.
                if room > text.size().x.min(70.0) {
                    let clip = Rect::from_min_size(pos2(from + 6.0, lane.top()), vec2(room, lane.height()));
                    let at = pos2(from + 6.0, lane.center().y - text.size().y / 2.0);
                    painter.with_clip_rect(clip).galley(at, text, label.ink);
                }
            }
            painter.rect_filled(pill, 4.0, theme.base.gamma_multiply(0.85));
            painter.galley(pill.min + vec2(4.0, 0.0), text, theme.subtext);
        }
    }
    let shown = doc.channels.iter().any(|c| c.on(p) && c.shown().is_some());
    if !shown {
        let font = FontId::proportional(13.0);
        painter.text(r.area.center(), Align2::CENTER_CENTER, "No visible channels", font, theme.overlay);
    }
    painter.rect_stroke(r.area, 0.0, Stroke::new(1.0 / ppp, theme.surface1), StrokeKind::Outside);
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
    let focus = st.focus.filter(|f| doc.channels[*f].on(p) && doc.channels[*f].shown().is_some());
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
        let pad = (1.5 * ppp).min((bottom - top) * 0.15);
        let text = doc.is_text(c);
        let two_state = lane.bit.is_some() || cache.states.iter().all(|v| *v == 0.0 || *v == 1.0);
        for Span { from, to, value } in draw::spans(map, &lane.runs) {
            // Zero is the resting state of codes and switches.
            let resting = value == Some(0.0) && (two_state || !text);
            let (color, alpha) = match value {
                _ if resting => (env.theme.surface1, 0.35),
                None => (theme_ink(env.theme, c), 0.7),
                Some(_) if two_state => (theme_ink(env.theme, c), 0.8),
                Some(v) => {
                    let rank = cache.states.partition_point(|s| *s < v);
                    (env.theme.ink(crate::theme::Ink::series(rank)), 0.75)
                }
            };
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
                    let ink = if resting { env.theme.subtext } else { crate::theme::ON_INK };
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
        let half_width = if focus == Some(i) { 1.1 } else { 0.75 } * ppp;
        let strength = if doc.x.as_ref().is_some_and(|x| x.sorted) {
            draw::fade(&mut scene.points[from..], map.width, 2.0 * half_width, ppp)
        } else {
            1.0
        };
        let line = Line { points: from..scene.points.len(), color, half_width };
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
            scene.lines.push(Line { points: from..scene.points.len(), color, half_width: 2.2 * ppp });
        }
    }
    let scene = Arc::new(scene);
    st.scenes.insert(p, scene.clone());
    (scene, labels)
}

fn theme_ink(theme: &Theme, c: &Channel) -> Color32 {
    theme.ink(c.ink)
}

fn paint_x_axis(doc: &Doc, ui: &Ui, theme: &Theme, rects: &[PlotRects], r: Rect, full: Rect) {
    let Some(x) = &doc.x else { return };
    let painter = ui.painter();
    let font = FontId::proportional(FONT);
    let bottom = rects.last().map_or(r.top(), |p| p.area.bottom());
    let mut free = f32::NEG_INFINITY;
    for t in axis::x_ticks(x.kind, doc.view.0, doc.view.1, r.width() as f64 / 90.0) {
        let at = r.left() + unlerp(doc.view, t.at) as f32 * r.width();
        painter.text(pos2(at, bottom + 6.0), Align2::CENTER_TOP, t.label, font.clone(), theme.subtext);
        if let Some(sub) = t.sub {
            let text = painter.layout_no_wrap(sub, font.clone(), theme.overlay);
            let left = (at - text.size().x / 2.0).clamp(full.left() + 4.0, full.right() - text.size().x - 4.0);
            if left > free {
                free = left + text.size().x + 8.0;
                painter.galley(pos2(left, bottom + 21.0), text, theme.overlay);
            }
        }
    }
    if x.kind == axis::XKind::Number {
        let unit = if x.unit.is_empty() { String::new() } else { format!(" ({})", x.unit) };
        let at = pos2(r.center().x, bottom + 21.0);
        painter.text(at, Align2::CENTER_TOP, format!("{}{unit}", x.name), font, theme.overlay);
    }
}

fn paint_events(doc: &Doc, ui: &Ui, theme: &Theme, rects: &[PlotRects], map: &XMap, ppp: f32) {
    let painter = ui.painter();
    for c in doc.channels.iter().filter(|c| c.style == Style::Events) {
        let Some(cache) = c.shown() else { continue };
        let events = draw::events(map, &cache.lanes[0].runs);
        let color = theme.ink(c.ink);
        let faint = if events.len() > 200 { 0.25 } else { 0.7 };
        for r in rects {
            for (px, _) in &events {
                let x = r.area.left() + *px as f32 / ppp;
                painter.vline(x, r.area.y_range(), Stroke::new(1.0, color.gamma_multiply(faint)));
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
            let text = doc.label(c, v).map_or_else(|| describe(doc, c, v), str::to_owned);
            let text = painter.layout_no_wrap(text, FontId::proportional(10.5), color);
            let at = top.area.left_top() + vec2(*px as f32 / ppp + 3.0, 2.0);
            let tag = Rect::from_min_size(at, vec2(text.size().x.min(room - 2.0) + 4.0, text.size().y));
            painter.rect_filled(tag, 3.0, theme.base.gamma_multiply(0.85));
            painter.with_clip_rect(tag).galley(at + vec2(2.0, 0.0), text, color);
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
    theme: &Theme,
    rects: &[PlotRects],
    p: usize,
    pos: Pos2,
    map: &XMap,
    ppp: f32,
) {
    let (Some(row), Some(x)) = (st.row, &doc.x) else { return };
    let painter = ui.painter();
    let at = map.x[row];
    let sx = rects[p].area.left() + map.px(at) as f32 / ppp;
    let on_screen = rects[p].area.x_range().expand(1.0).contains(sx);
    if on_screen {
        for r in rects {
            painter.vline(sx, r.area.y_range(), Stroke::new(1.0, theme.overlay.gamma_multiply(0.7)));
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
                painter.circle(pos2(sx, y), 3.5, theme.ink(c.ink), Stroke::new(1.5, theme.base));
            }
            let d = (y - pos.y).abs();
            if q == p && d < closest.0 {
                closest = (d, Some(i));
            }
        }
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
    let title = painter.layout_no_wrap(axis::x_value(x.kind, at, x.step), font.clone(), theme.text);
    let color = |e: &Entry| if e.strong { theme.text } else { theme.subtext };
    let rows: Vec<_> = entries
        .iter()
        .map(|e| {
            let name = painter.layout(e.name.clone(), font.clone(), color(e), 260.0);
            let value =
                painter.layout(e.value.clone(), font.clone(), if e.strong { theme.text } else { theme.subtext }, 260.0);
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
    painter.rect(card, 8.0, theme.mantle.gamma_multiply(0.96), Stroke::new(1.0, theme.surface1), StrokeKind::Inside);
    painter.galley(card.min + vec2(10.0, 7.0), title, theme.text);
    let mut y = card.top() + 28.0;
    for r in &rows {
        let (e, name, value, height) = r;
        if e.strong {
            let band = Rect::from_min_size(pos2(card.left() + 4.0, y - 1.5), vec2(width - 8.0, *height));
            painter.rect_filled(band, 4.0, theme.surface0);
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
