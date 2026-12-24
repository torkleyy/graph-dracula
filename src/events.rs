//! The list of events: when the states, bits and events of the visible channels began and how long they lasted.

use crate::{
    axis::{self, XKind},
    config::Style,
    doc::{Channel, Doc, Range, Source},
    names::cut,
    plots::{self, PlotState},
    theme::{Theme, medium},
    time::duration,
};
use eframe::egui::{self, Align, CursorIcon, FontId, Layout as Flow, Rect, RichText, Sense, TextEdit, Ui, pos2, vec2};
use std::collections::HashMap;

/// Nobody reads further than this.
const MOST: usize = 100_000;
const ROW: f32 = 22.0;

pub struct Event {
    /// None if the clock was set back, by as many seconds as `value` says.
    channel: Option<usize>,
    bit: Option<u8>,
    value: f64,
    /// Where on the x axis. Events of that style have no length.
    span: Range,
}

#[derive(Default)]
pub struct State {
    /// The revision of the document that the list was made for.
    made_for: Option<u64>,
    list: Vec<Event>,
    filter: String,
    /// The events that pass the filter, and the filter at that time.
    found: Vec<usize>,
    searched: Option<String>,
}

/// Whether there is something to list.
pub fn possible(doc: &Doc) -> bool {
    let Some(x) = doc.x.as_ref().filter(|x| x.sorted()) else { return false };
    !x.jumps.is_empty() || doc.channels.iter().any(|c| !c.style.on_axis() && c.shown().is_some() && !doc.is_hidden(c))
}

/// Everything but the resting states, in the order in which it began.
fn collect(doc: &Doc) -> Vec<Event> {
    let Some(x) = &doc.x else { return Vec::new() };
    let jump = |(at, by): &(f64, f64)| Event { channel: None, bit: None, value: *by, span: (*at, *at) };
    let mut list: Vec<Event> = x.jumps.iter().map(jump).collect();
    for (channel, c) in doc.channels.iter().enumerate() {
        let Some(cache) = c.shown().filter(|_| !doc.is_hidden(c)) else { continue };
        for lane in &cache.lanes {
            let runs = &lane.runs;
            let end = |n: usize| match runs.start.get(n + 1) {
                Some(next) => x.values[*next as usize],
                None => x.values.last().copied().unwrap_or(0.0),
            };
            for (n, (row, value)) in runs.start.iter().zip(&runs.value).enumerate() {
                let resting = c.style != Style::Events && doc.is_resting(c, cache.is_switch(lane), *value);
                if value.is_nan() || resting {
                    continue;
                }
                let from = x.values[*row as usize];
                let to = if c.style == Style::Events { from } else { end(n) };
                list.push(Event { channel: Some(channel), bit: lane.bit, value: *value, span: (from, to) });
            }
        }
    }
    list.sort_by(|a, b| a.span.0.total_cmp(&b.span.0));
    let mut list = join_slots(doc, list);
    list.truncate(MOST);
    list
}

/// Devices report errors in several columns such as `E1` and `E2`, and one may move from one to the next. That is still
/// the same error, which goes on in the row where it ends in the other column.
fn join_slots(doc: &Doc, list: Vec<Event>) -> Vec<Event> {
    // Columns that only differ in their numbers belong together. That something is on says nothing about another one.
    let kind = |c: &Channel| {
        let Source::Column(i) = c.source else { return None };
        let table = c.lookup.clone().filter(|_| c.style == Style::State && !is_switch(c))?;
        Some((table, doc.columns[i].chars().filter(|c| !c.is_ascii_digit()).collect::<String>()))
    };
    let kinds: Vec<_> = doc.channels.iter().map(kind).collect();
    // The events that may go on, and the channel where each one was last.
    let mut open: HashMap<_, Vec<(usize, Option<usize>)>> = HashMap::new();
    let mut out: Vec<Event> = Vec::with_capacity(list.len());
    for e in list {
        if let Some(kind) = e.channel.and_then(|i| kinds[i].as_ref()) {
            let all = open.entry((kind, e.value.to_bits())).or_default();
            all.retain(|(i, _)| out[*i].span.1 >= e.span.0);
            if let Some((i, last)) = all.iter_mut().find(|(i, last)| out[*i].span.1 == e.span.0 && *last != e.channel) {
                (out[*i].span.1, *last) = (e.span.1, e.channel);
                continue;
            }
            all.push((out.len(), e.channel));
        }
        out.push(e);
    }
    out
}

fn channel<'a>(doc: &'a Doc, e: &Event) -> Option<&'a Channel> {
    e.channel.map(|i| &doc.channels[i])
}

fn text(doc: &Doc, e: &Event) -> String {
    let Some(c) = channel(doc, e) else {
        return format!("Clock set back by {}", duration(e.value));
    };
    match e.bit {
        Some(bit) => {
            let state = c.bit_state(bit, true).map(|s| format!(": {s}")).unwrap_or_default();
            c.bit_name(bit) + &state
        }
        None if is_plain_switch(doc, c, e) => c.name.clone(),
        None => plots::describe(doc, c, e.value),
    }
}

/// The value of a switch without texts says no more than that it is on.
fn is_plain_switch(doc: &Doc, c: &Channel, e: &Event) -> bool {
    c.style == Style::State && is_switch(c) && doc.label(c, e.value).is_none()
}

fn is_switch(c: &Channel) -> bool {
    c.shown().is_some_and(|s| s.lanes.iter().any(|l| s.is_switch(l)))
}

fn detail<'a>(doc: &'a Doc, e: &Event) -> Option<&'a str> {
    doc.detail(channel(doc, e)?, e.value).filter(|_| e.bit.is_none())
}

fn name<'a>(doc: &'a Doc, e: &Event) -> &'a str {
    // The name of a bit usually says enough.
    let named = |c: &&Channel| e.bit.is_some_and(|b| c.bits.contains_key(&b)) || is_plain_switch(doc, c, e);
    let c = channel(doc, e).filter(|c| !named(c));
    c.map_or("", |c| &c.name)
}

fn matches(doc: &Doc, e: &Event, needle: &str) -> bool {
    let has = |s: &str| s.to_lowercase().contains(needle);
    channel(doc, e).is_some_and(|c| has(&c.name)) || has(&text(doc, e)) || detail(doc, e).is_some_and(has)
}

/// The list, for a panel below the plots. Returns whether to close it.
pub fn show(doc: &mut Doc, st: &mut PlotState, ui: &mut Ui, theme: &Theme) -> bool {
    if st.events.made_for != Some(doc.revision) {
        (st.events.made_for, st.events.searched) = (Some(doc.revision), None);
        st.events.list = collect(doc);
    }
    let mut close = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new("Events").font(medium(13.0)).color(theme.text));
        ui.with_layout(Flow::right_to_left(Align::Center), |ui| {
            close = ui.button(RichText::new("×").color(theme.overlay)).on_hover_text("Close").clicked();
            let field = TextEdit::singleline(&mut st.events.filter)
                .align(egui::Align2::LEFT_CENTER)
                .hint_text("Filter")
                .margin(vec2(8.0, 3.0));
            ui.add(field.desired_width(170.0));
            let (found, all) = (st.events.found.len(), st.events.list.len());
            let all = if all < MOST { all.to_string() } else { format!("the first {}", axis::grouped(MOST as f64, 0)) };
            let count = if found < st.events.list.len() { format!("{found} of {all}") } else { all };
            ui.label(RichText::new(count).size(12.0).color(theme.overlay));
        });
    });
    if st.events.searched.as_ref() != Some(&st.events.filter) {
        let needle = st.events.filter.trim().to_lowercase();
        let all = 0..st.events.list.len();
        st.events.found = all.filter(|i| needle.is_empty() || matches(doc, &st.events.list[*i], &needle)).collect();
        st.events.searched = Some(st.events.filter.clone());
    }
    if st.events.found.is_empty() {
        let none = if st.events.list.is_empty() { "None of the visible channels has any" } else { "Nothing found" };
        ui.label(RichText::new(none).color(theme.overlay));
        return close;
    }
    let mut go = None;
    ui.spacing_mut().item_spacing.y = 0.0;
    let scroll = egui::ScrollArea::vertical().auto_shrink(false);
    let height = if st.names.touch { 36.0 } else { ROW };
    scroll.show_rows(ui, height, st.events.found.len(), |ui, rows| {
        for n in rows {
            let e = &st.events.list[st.events.found[n]];
            let (row, r) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click());
            let r = r.on_hover_cursor(CursorIcon::PointingHand);
            paint(doc, st.row, e, ui, theme, row, r.hovered());
            if r.hovered() {
                st.mark = Some(e.span);
                st.focus = e.channel;
            }
            if r.clicked() {
                go = Some(e.span);
            }
            if let Some(detail) = detail(doc, e) {
                r.on_hover_text(detail);
            }
        }
    });
    if let Some(span) = go {
        plots::go_to(doc, st, span);
    }
    close
}

fn paint(doc: &Doc, cursor: Option<usize>, e: &Event, ui: &Ui, theme: &Theme, row: Rect, hovered: bool) {
    let Some(x) = &doc.x else { return };
    let now = cursor.and_then(|row| x.values.get(row)).is_some_and(|at| (e.span.0..=e.span.1).contains(at));
    if hovered || now {
        let strength = if hovered { 0.9 } else { 0.5 };
        ui.painter().rect_filled(row, 5.0, theme.edge().gamma_multiply(strength));
    }
    let mut left = row.left() + 8.0;
    let mut put = |text: String, font: FontId, color, width: f32| {
        let room = width.min(row.right() - left - 8.0);
        if room > 12.0 && !text.is_empty() {
            let g = cut(ui, text, font, color, room);
            ui.painter().galley(pos2(left, row.center().y - g.size().y / 2.0), g, color);
        }
        left += width + 12.0;
    };
    let small = || FontId::proportional(12.5);
    let long = x.values.last().zip(x.values.first()).is_some_and(|(b, a)| b - a > 86_400.0);
    if let Some(date) = axis::date(x.kind, e.span.0).filter(|_| long) {
        put(date, small(), theme.overlay, 48.0);
    }
    put(axis::x_value(x.kind, e.span.0, x.step, x.decimals), medium(12.5), theme.text, 84.0);
    let length = match (e.span.1 - e.span.0, x.kind) {
        (0.0, _) => String::new(),
        (d, XKind::Time { .. }) => duration(d),
        (d, XKind::Number) => format!("{} {}", axis::value(d, None, x.decimals, d), x.unit).trim_end().to_owned(),
    };
    put(length, small(), theme.subtext, 86.0);
    let mut text = text(doc, e);
    let name = name(doc, e);
    let dot = pos2(left + 4.0, row.center().y);
    let ink = channel(doc, e).map_or(theme.warning(), |c| theme.ink(c.lane_ink(e.bit)));
    ui.painter().circle_filled(dot, 3.5, ink);
    left += 16.0;
    let mut put = |text: String, color| {
        let room = row.right() - left - 8.0;
        if room > 12.0 {
            let g = cut(ui, text, FontId::proportional(13.0), color, room);
            let width = g.size().x;
            ui.painter().galley(pos2(left, row.center().y - g.size().y / 2.0), g, color);
            left += width + 10.0;
        }
    };
    if !name.is_empty() {
        put(name.to_owned(), theme.subtext);
    }
    put(std::mem::take(&mut text), theme.text);
    if let Some(detail) = detail(doc, e) {
        put(detail.lines().next().unwrap_or_default().to_owned(), theme.overlay);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, csv};

    fn list(src: &str, config: &str) -> (Doc, Vec<(f64, f64, String)>) {
        let table = csv::load(src.as_bytes(), &Default::default()).unwrap();
        let doc = Doc::for_tests(table, Config::parse(config).unwrap());
        let list = collect(&doc).iter().map(|e| (e.span.0, e.span.1, text(&doc, e))).collect();
        (doc, list)
    }

    #[test]
    fn lists_what_is_not_resting() {
        let src = "time,err,flags,note,v\n0,0,0,,1\n1,7,1,start,2\n2,7,1,,3\n3,0,0,,4\n4,9,1,stop,5\n5,9,1,,6\n";
        let config = r#"
            [[channel]]
            column = "err"
            lookup = "errors"
            [[channel]]
            column = "flags"
            bits = { 0 = { name = "Valve", on = "heat" } }
            [[channel]]
            column = "note"
            style = "events"
            [[channel]]
            column = "v"
            [lookup.errors]
            7 = { text = "Hot", detail = "Let it cool down" }
        "#;
        let (doc, list) = list(src, config);
        let list: Vec<_> = list.iter().map(|(a, b, t)| (*a, *b, t.as_str())).collect();
        assert_eq!(
            list,
            [
                (1.0, 3.0, "7 · Hot"),
                (1.0, 3.0, "Valve: heat"),
                (1.0, 1.0, "start"),
                (4.0, 5.0, "9"),
                (4.0, 5.0, "Valve: heat"),
                (4.0, 4.0, "stop"),
            ]
        );
        assert!(possible(&doc));
        let events = collect(&doc);
        assert_eq!(detail(&doc, &events[0]), Some("Let it cool down"));
        assert!(matches(&doc, &events[0], "cool") && !matches(&doc, &events[3], "cool"));
    }

    #[test]
    fn an_error_that_moves_to_another_column_stays_one() {
        let src = "time,E1,E2\n0,0,0\n1,7,0\n2,9,7\n3,9,7\n4,0,0\n5,7,0\n6,0,0\n";
        let config = "[[channel]]\ncolumn = \"E*\"\nlookup = \"e\"\nstyle = \"state\"\n[lookup.e]\n7 = \"Hot\"";
        let (_, list) = list(src, config);
        assert_eq!(list.iter().map(|e| (e.0, e.1)).collect::<Vec<_>>(), [(1.0, 4.0), (2.0, 4.0), (5.0, 6.0)]);
        // It may come back, too.
        let src = "time,E1,E2\n0,0,0\n1,7,0\n2,0,7\n3,7,0\n4,0,0\n";
        assert_eq!(self::list(src, config).1, [(1.0, 4.0, "7 · Hot".to_owned())]);
        // The same state of two devices is not the same event.
        let src = "time,Pump 1,Pump 2\n0,0,0\n1,1,0\n2,1,1\n3,0,1\n4,0,0\n5,1,0\n6,0,1\n7,0,0\n";
        let config = config.replace("E*", "Pump*").replace("7 =", "1 =");
        assert_eq!(self::list(src, &config).1.len(), 4);
    }
}
