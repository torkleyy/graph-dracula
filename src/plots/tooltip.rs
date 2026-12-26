//! The values at the pointer, on a card next to it.

use super::{Env, PlotState, describe_at};
use crate::{
    axis,
    config::Style,
    doc::{Channel, Doc},
    names::{cut, value_width},
    theme::medium,
};
use eframe::egui::{self, Align2, Color32, FontId, Id, LayerId, Order, Pos2, Rect, Stroke, StrokeKind, Ui, pos2, vec2};

const ROW: f32 = 18.0;
const TITLE: f32 = 26.0;
/// The most room for a name and for a value.
const NAME: f32 = 240.0;
const VALUE: f32 = 220.0;
/// From the pointer to the card.
const AWAY: egui::Vec2 = vec2(18.0, 14.0);

struct Row {
    channel: usize,
    ink: Color32,
    name: String,
    value: String,
    /// Room for the value, so that the card stays as it is while that changes.
    width: f32,
}

/// What the channels of a plot have at a row: the lines, the states and the bits that are set. Events count anywhere.
fn rows(doc: &Doc, env: &Env, ui: &Ui, p: usize, row: usize) -> Vec<Row> {
    let mut out = Vec::new();
    let seen = |c: &Channel| if c.style == Style::Events { !doc.is_hidden(c) } else { c.on(p) };
    for (channel, c) in doc.channels.iter().enumerate().filter(|(_, c)| seen(c)) {
        let Some(cache) = c.shown() else { continue };
        if c.style == Style::Events && c.at(row).is_nan() {
            continue;
        }
        let set = |b: &u8| c.register(row).is_some_and(|v| v >> b & 1 == 1);
        let bits: Vec<u8> = cache.lanes.iter().filter_map(|l| l.bit).filter(set).collect();
        for b in &bits {
            let value = c.bit_state(*b, true).unwrap_or_default().to_owned();
            out.push(Row {
                channel,
                ink: env.theme.ink(c.lane_ink(Some(*b))),
                name: c.bit_name(*b),
                value,
                width: 0.0,
            });
        }
        if bits.is_empty() {
            let (value, width) = (describe_at(doc, c, Some(row)), value_width(doc, ui, c, &medium(12.5)));
            out.push(Row { channel, ink: env.theme.ink(c.ink), name: c.name.clone(), value, width });
        }
    }
    out
}

/// Where a card goes: below the pointer on the right, or else on the left, and always within the window.
fn place(pointer: Pos2, size: egui::Vec2, screen: Rect) -> Rect {
    let mut min = pointer + AWAY;
    if min.x + size.x > screen.right() {
        min.x = (pointer.x - AWAY.x - size.x).max(screen.left());
    }
    min.y = min.y.min(screen.bottom() - size.y).max(screen.top());
    Rect::from_min_size(min, size)
}

/// The card stays above the `bottom`, where the time stands.
pub fn paint(doc: &Doc, st: &PlotState, ui: &Ui, env: &Env, p: usize, pointer: Pos2, bottom: f32) {
    let (Some(row), Some(x)) = (st.row, &doc.x) else { return };
    let theme = env.theme;
    let screen = ui.ctx().content_rect().shrink(6.0).with_max_y(bottom);
    let mut rows = rows(doc, env, ui, p, row);
    let most = ((screen.height() - TITLE - 10.0) / ROW).max(2.0) as usize;
    let missing = if rows.len() > most { rows.len() + 1 - most } else { 0 };
    rows.truncate(rows.len() - missing);

    let at = x.values.at(row);
    let time = axis::x_value(x.kind, at, x.step, x.decimals);
    let title = axis::date(x.kind, at).map_or_else(|| time.clone(), |date| format!("{date}  {time}"));
    let title = ui.painter().layout_no_wrap(title, medium(12.5), theme.text);
    let texts: Vec<_> = rows
        .iter()
        .map(|r| {
            let name = if st.near == Some(r.channel) { theme.text } else { theme.subtext };
            let name = cut(ui, r.name.clone(), FontId::proportional(12.5), name, NAME);
            (name, cut(ui, r.value.clone(), medium(12.5), theme.text, VALUE))
        })
        .collect();
    let names = texts.iter().map(|t| t.0.size().x).fold(0.0, f32::max);
    let values = texts.iter().zip(&rows).map(|(t, r)| t.1.size().x.max(r.width.min(VALUE))).fold(0.0, f32::max);
    let width = (names + values + 52.0).max(title.size().x + 24.0).ceil();
    let lines = rows.len() + missing.min(1);
    let card = place(pointer, vec2(width, TITLE + ROW * lines as f32 + 8.0), screen);

    let painter = ui.ctx().layer_painter(LayerId::new(Order::Tooltip, Id::unique("values")));
    painter.add(ui.visuals().popup_shadow.as_shape(card, 8.0));
    painter.rect(card, 8.0, theme.plot(), Stroke::new(1.0, theme.edge()), StrokeKind::Inside);
    painter.galley(card.min + vec2(12.0, 7.0), title, theme.text);
    for (n, (r, (name, value))) in rows.iter().zip(texts).enumerate() {
        let line = Rect::from_min_size(card.min + vec2(4.0, TITLE + ROW * n as f32), vec2(width - 8.0, ROW));
        let y = line.center().y;
        if st.near == Some(r.channel) {
            painter.rect_filled(line, 4.0, theme.edge().gamma_multiply(0.7));
        }
        let dot = Rect::from_center_size(pos2(line.left() + 12.0, y), vec2(8.0, 8.0));
        painter.rect_filled(dot, 2.7, r.ink);
        painter.galley(pos2(line.left() + 23.0, y - name.size().y / 2.0), name, theme.subtext);
        painter.galley(pos2(line.right() - 8.0 - value.size().x, y - value.size().y / 2.0), value, theme.text);
    }
    if missing > 0 {
        let at = pos2(card.left() + 27.0, card.top() + TITLE + ROW * (rows.len() as f32 + 0.5));
        painter.text(at, Align2::LEFT_CENTER, format!("+ {missing} more"), FontId::proportional(12.5), theme.overlay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_card_stays_in_the_window_and_off_the_pointer() {
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 600.0));
        for at in [pos2(10.0, 10.0), pos2(500.0, 300.0), pos2(990.0, 590.0), pos2(990.0, 5.0), pos2(3.0, 598.0)] {
            let card = place(at, vec2(300.0, 200.0), screen);
            assert!(screen.contains_rect(card) && !card.contains(at), "{at:?} {card:?}");
        }
    }
}
