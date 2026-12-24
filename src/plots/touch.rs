//! What fingers do on the plots: one pans, scrolls or places the cursor, two zoom.

use super::{PlotRects, PlotState, Target, pan_x, pan_y, rects_of, reset_target, x_sorted, y_axes, zoom_x, zoom_y};
use crate::{config::Side, doc::Doc, draw::XMap};
use eframe::egui::{Id, Pos2, Rect, Response, Sense, Ui, Vec2, vec2};

/// How fast a swipe runs out, and the speed at which it ends, in points per second.
const FRICTION: f32 = 4.0;
const REST: f32 = 15.0;
/// A tap this close to the cursor removes it.
const CLOSE: f32 = 14.0;

/// What a finger moves. It is settled when the drag starts, so that a slanted swipe does not do both.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Way {
    Along,
    Down,
    /// Along x and the y axes at once.
    Free,
}

#[derive(Default)]
pub struct State {
    /// The row that was tapped. Its values stay next to the names.
    pub pin: Option<usize>,
    /// The one before, in case the tap begins a double-tap.
    before: Option<usize>,
    /// A tap in this frame.
    tap: Option<Pos2>,
    /// How far the plots are scrolled, and how far they can be. In points.
    pub scroll: f32,
    pub over: f32,
    drag: Option<Way>,
    /// The plots go on after a swipe, by as many points per second.
    fling: Vec2,
    /// What two fingers zoom.
    pinch: Option<Target>,
    /// Two fingers were down. Until all are gone, they neither pan nor tap.
    pinched: bool,
    /// From the finger to the middle of the time below the plots, while that is dragged.
    grab: f32,
}

impl Way {
    fn of(self, by: Vec2) -> Vec2 {
        match self {
            Self::Along => vec2(by.x, 0.0),
            Self::Down => vec2(0.0, by.y),
            Self::Free => by,
        }
    }
}

/// Whether a drag on `target` moves this axis. On a plot over time, the lines would soon be out of sight, unless the axis
/// was zoomed.
fn is_loose(doc: &Doc, target: Target, (p, side): (usize, Side)) -> bool {
    matches!(target, Target::Y(..)) || !x_sorted(doc) || doc.plots[p].axes[side as usize].manual
}

/// To be called before `act`. The first of the `areas` below two fingers is what these zoom.
pub fn begin(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    areas: &[(Target, Rect)],
    rects: &[PlotRects],
    x_axis: Rect,
    screen: Rect,
) {
    let (fingers, touching) = ui.input(|i| (i.multi_touch(), i.any_touches()));
    let (pressed, released) = ui.input(|i| (i.pointer.any_pressed(), i.pointer.any_released()));
    if pressed || st.jump.is_some() {
        st.touch.fling = Vec2::ZERO;
    }
    if st.touch.pinched && !touching {
        if released {
            ui.ctx().request_repaint();
        } else {
            (st.touch.pinched, st.touch.pinch) = (false, None);
        }
    }
    // Between the plots and beside them. The names only react to taps.
    let r = ui.interact(screen, Id::unique("scroll"), Sense::drag());
    if r.dragged() && !pressed && !st.touch.pinched {
        st.touch.scroll -= r.drag_delta().y;
    } else if r.drag_stopped() && !st.touch.pinched {
        st.touch.fling = Way::Down.of(ui.input(|i| i.pointer.velocity()));
    }
    if st.touch.fling != Vec2::ZERO && !touching {
        let dt = ui.input(|i| i.stable_dt).min(0.1);
        let by = st.touch.fling * dt;
        st.touch.fling *= (-FRICTION * dt).exp();
        if st.touch.fling.length() < REST {
            st.touch.fling = Vec2::ZERO;
        }
        st.touch.scroll -= by.y;
        if by.x != 0.0 {
            st.land(doc);
            pan_x(doc, x_axis, by.x);
        }
        ui.ctx().request_repaint();
    }

    let Some(fingers) = fingers else { return };
    let center = fingers.center_pos;
    (st.touch.pinched, st.touch.drag, st.touch.fling) = (true, None, Vec2::ZERO);
    if st.touch.pinch.is_none() && ui.ctx().layer_id_at(center).is_none_or(|l| l == ui.layer_id()) {
        st.touch.pinch = areas.iter().find(|(_, r)| r.contains(center)).map(|a| a.0);
    }
    let Some(target) = st.touch.pinch else { return };
    let factor = |spread: f32| if spread > 0.0 && spread.is_finite() { 1.0 / spread as f64 } else { 1.0 };
    let (by, spread) = (fingers.translation_delta, fingers.zoom_delta_2d);
    if by == Vec2::ZERO && spread == Vec2::splat(1.0) {
        return;
    }
    st.land(doc);
    let along = !matches!(target, Target::Y(..));
    if along {
        pan_x(doc, x_axis, by.x);
        zoom_x(doc, x_axis, center.x, factor(spread.x));
    }
    // Over time, y only changes if one finger is above the other.
    let y = match target {
        Target::Y(..) => fingers.zoom_delta,
        _ if !x_sorted(doc) || spread.x == 1.0 => spread.y,
        _ => 1.0,
    };
    for axis in y_axes(target) {
        // The plot may have been hidden in the meantime.
        let Some(lines) = rects.iter().find(|r| r.plot == axis.0).map(|r| r.lines) else { continue };
        if is_loose(doc, target, axis) {
            pan_y(doc, lines, axis, by.y);
        }
        if y != 1.0 {
            zoom_y(doc, lines, axis, center.y, factor(y));
        }
    }
}

pub fn act(
    doc: &mut Doc,
    st: &mut PlotState,
    ui: &Ui,
    rects: &[PlotRects],
    x_axis: Rect,
    target: Target,
    r: &Response,
) {
    if st.touch.pinched {
        return;
    }
    if r.double_clicked() {
        // The first tap was not about the values there.
        st.touch.pin = st.touch.before;
        reset_target(doc, st, target);
        return;
    }
    let along = !matches!(target, Target::Y(..));
    if r.clicked() && !r.long_touched() && along {
        st.touch.tap = r.interact_pointer_pos();
    }
    let axes = y_axes(target);
    let (pressed, way, speed) =
        ui.input(|i| (i.pointer.any_pressed(), i.pointer.total_drag_delta(), i.pointer.velocity()));
    if r.drag_started() {
        let way = way.unwrap_or_default();
        st.touch.drag = Some(match target {
            Target::X => Way::Along,
            _ if axes.iter().any(|a| is_loose(doc, target, *a)) => Way::Free,
            Target::Plot(_) if way.x.abs() >= way.y.abs() || st.touch.over == 0.0 => Way::Along,
            _ => Way::Down,
        });
    }
    let Some(way) = st.touch.drag else { return };
    // Browsers report a second finger as if the first one had jumped there.
    if r.dragged() && !pressed && r.drag_delta() != Vec2::ZERO {
        let by = way.of(r.drag_delta());
        st.land(doc);
        if along && by.x != 0.0 {
            pan_x(doc, x_axis, by.x);
        }
        if way == Way::Down {
            st.touch.scroll -= by.y;
        } else if by.y != 0.0 {
            for axis in axes.into_iter().filter(|a| is_loose(doc, target, *a)).collect::<Vec<_>>() {
                pan_y(doc, rects_of(rects, axis.0).lines, axis, by.y);
            }
        }
    }
    if r.drag_stopped() {
        st.touch.drag = None;
        st.touch.fling = match way {
            Way::Down => way.of(speed),
            _ if along => Way::Along.of(speed),
            _ => Vec2::ZERO,
        };
    }
}

/// Places the cursor after a tap, or removes it if that is where it was. `row` finds the sample at a position.
pub fn place(st: &mut PlotState, at: impl Fn(usize) -> f32, row: impl FnOnce(Pos2) -> Option<usize>) {
    let Some(tap) = st.touch.tap.take() else { return };
    let there = st.touch.pin.is_some_and(|pin| (at(pin) - tap.x).abs() < CLOSE);
    let pin = if there { None } else { row(tap) };
    st.touch.before = std::mem::replace(&mut st.touch.pin, pin);
}

/// Lets a finger drag the cursor by the time below the plots, whose place is `pill`.
pub fn drag_cursor(st: &mut PlotState, ui: &Ui, map: &XMap, left: f32, pill: Rect) {
    // On curves, x alone does not tell the sample.
    if map.curve.is_some() {
        return;
    }
    let r = ui.interact(pill.expand2(vec2(8.0, 9.0)), Id::unique("time at the cursor"), Sense::drag());
    let Some(pos) = r.interact_pointer_pos().filter(|_| !st.touch.pinched) else { return };
    if r.drag_started() {
        st.touch.grab =
            st.touch.pin.map_or(0.0, |pin| left + map.px(map.x.at(pin)) as f32 / ui.pixels_per_point() - pos.x);
    }
    if r.dragged() {
        let px = ((pos.x + st.touch.grab - left) * ui.pixels_per_point()) as f64;
        let row = map.nearest(px.clamp(0.0, map.width));
        if row != st.touch.pin {
            st.touch.pin = row;
            ui.ctx().request_repaint();
        }
    }
}
