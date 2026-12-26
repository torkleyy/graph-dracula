//! The dialog that opens a live stream.

use crate::{
    stream::{self, Address, BAUD},
    theme::Theme,
};
use eframe::egui::{self, Align, Button, ComboBox, Key, Layout, RichText, TextEdit, Ui, vec2};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

const FIELD: f32 = 300.0;
const RATES: [u32; 11] =
    [9600, 19_200, 38_400, 57_600, 115_200, 230_400, 250_000, 460_800, 500_000, 921_600, 2_000_000];

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Serial,
    Connect,
    Listen,
    Udp,
}

/// Names of ports and of the devices there.
type Ports = Arc<Mutex<Option<Vec<(String, String)>>>>;

pub struct Connect {
    kind: Kind,
    /// Kept up to date by a thread for as long as the dialog is open.
    ports: Ports,
    serial: Option<String>,
    baud: String,
    server: String,
    port: String,
    own: String,
}

pub enum Answer {
    Open(Address),
    Cancel,
}

impl Connect {
    /// `last` are the addresses that were used before, the latest one at the end.
    pub fn new(ctx: &egui::Context, last: &[String]) -> Self {
        let ports = Ports::default();
        let (shared, ctx) = (Arc::downgrade(&ports), ctx.clone());
        std::thread::spawn(move || {
            while shared.strong_count() > 0 {
                let now = Some(stream::ports());
                let Some(ports) = shared.upgrade() else { return };
                let new = *ports.lock().unwrap() != now;
                if new {
                    *ports.lock().unwrap() = now;
                    ctx.request_repaint();
                }
                drop(ports);
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        let mut c = Self {
            kind: Kind::Serial,
            ports,
            serial: None,
            baud: BAUD.to_string(),
            server: String::new(),
            port: "9000".into(),
            own: stream::own_address().map_or("this computer".into(), |ip| ip.to_string()),
        };
        for address in last.iter().filter_map(|a| Address::parse(a)?.ok()) {
            match address {
                Address::Serial(port, baud) => {
                    (c.kind, c.serial, c.baud) = (Kind::Serial, Some(port), baud.to_string());
                }
                Address::Connect(to) => (c.kind, c.server) = (Kind::Connect, to),
                Address::Listen(port) => (c.kind, c.port) = (Kind::Listen, port.to_string()),
                Address::Udp(port) => (c.kind, c.port) = (Kind::Udp, port.to_string()),
                Address::Input => {}
            }
        }
        c
    }

    fn address(&self) -> Option<Address> {
        let port = || self.port.trim().parse().ok().filter(|p| *p > 0);
        match self.kind {
            Kind::Serial => Some(Address::Serial(self.serial.clone()?, stream::baud(&self.baud)?)),
            Kind::Connect => {
                let to = self.server.trim();
                let to = to.strip_prefix("tcp://").unwrap_or(to);
                Address::parse(&format!("tcp://{to}"))?.ok().filter(|a| matches!(a, Address::Connect(_)))
            }
            Kind::Listen => port().map(Address::Listen),
            Kind::Udp => port().map(Address::Udp),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, theme: &Theme, open: Button) -> Option<Answer> {
        ui.set_width(430.0);
        ui.label(RichText::new("Live stream").font(crate::theme::semibold(16.0)).color(theme.text));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let kinds = [
                (Kind::Serial, "Serial port", "A device on USB, such as an Arduino"),
                (Kind::Connect, "TCP client", "Connects to a server that sends lines"),
                (Kind::Listen, "TCP server", "Waits for devices that connect to this computer"),
                (Kind::Udp, "UDP", "Waits for datagrams"),
            ];
            for (kind, name, what) in kinds {
                if ui.add(Button::selectable(self.kind == kind, name)).on_hover_text(what).clicked() {
                    self.kind = kind;
                }
            }
        });
        ui.add_space(10.0);
        let mut hint = String::new();
        egui::Grid::new("stream").num_columns(2).min_col_width(90.0).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
            let field = |ui: &mut Ui, name: &str, text: &mut String, hint: &str| {
                ui.label(name);
                ui.add(TextEdit::singleline(text).hint_text(hint).margin(vec2(8.0, 4.0)).desired_width(FIELD));
                ui.end_row();
            };
            match self.kind {
                Kind::Serial => {
                    ui.label("Port");
                    self.serial_ports(ui, theme);
                    ui.end_row();
                    ui.label("Baud rate");
                    ui.horizontal(|ui| {
                        let text = TextEdit::singleline(&mut self.baud).margin(vec2(8.0, 4.0));
                        ui.add(text.desired_width(FIELD - 90.0));
                        crate::theme::menu(ui, "Common", |ui| {
                            for rate in RATES {
                                if ui.button(rate.to_string()).clicked() {
                                    self.baud = rate.to_string();
                                }
                            }
                        });
                    });
                    ui.end_row();
                }
                Kind::Connect => field(ui, "Server", &mut self.server, "192.168.1.20:9000"),
                Kind::Listen | Kind::Udp => {
                    field(ui, "Port", &mut self.port, "9000");
                    hint = format!("Devices in your network reach it at {}", self.own);
                }
            }
        });
        ui.add_space(8.0);
        for text in [hint.as_str(), stream::FORMS].into_iter().filter(|t| !t.is_empty()) {
            ui.label(RichText::new(text).size(12.0).color(theme.overlay));
        }
        ui.add_space(12.0);
        let address = self.address();
        let mut answer = None;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let enter = ui.input(|i| i.key_pressed(Key::Enter));
            if (ui.add_enabled(address.is_some(), open).clicked() || enter)
                && let Some(address) = address
            {
                answer = Some(Answer::Open(address));
            }
            if ui.add(Button::new("Cancel").min_size(vec2(72.0, 28.0))).clicked() {
                answer = Some(Answer::Cancel);
            }
        });
        answer
    }

    fn serial_ports(&mut self, ui: &mut Ui, theme: &Theme) {
        let Some(ports) = self.ports.lock().unwrap().clone() else {
            ui.colored_label(theme.overlay, "Looking for ports …");
            return;
        };
        // The one from the last time may be unplugged.
        if self.serial.as_ref().is_none_or(|s| !ports.iter().any(|p| p.0 == *s)) {
            self.serial = ports.first().map(|p| p.0.clone());
        }
        let Some(chosen) = &mut self.serial else {
            ui.colored_label(theme.overlay, "None found. It appears here when you plug it in.");
            return;
        };
        let text = |(port, what): &(String, String)| match what.as_str() {
            "" => stream::short(port).to_owned(),
            what => format!("{} · {what}", stream::short(port)),
        };
        let now = ports.iter().find(|p| p.0 == *chosen).map(text).unwrap_or_default();
        ComboBox::from_id_salt("port").selected_text(now).width(FIELD).truncate().show_ui(ui, |ui| {
            for port in &ports {
                ui.selectable_value(chosen, port.0.clone(), text(port)).on_hover_text(&port.0);
            }
        });
    }
}
