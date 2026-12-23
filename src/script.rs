//! Scripted input and screenshots for visual checks (`--features script`).
//!
//! `GRAPH_DRACULA_SCRIPT` names a file with one command per line:
//! `move x y`, `down left|right`, `up left|right`, `tap` (both in one frame), `scroll dx dy`, `shift on|off`, `cmd KEY`,
//! `ctrl KEY`, `key KEY`, `text …`, `set theme|layout NAME`, `size w h`, `wait FRAMES`, `shot file.bmp`, `bench FRAMES`
//! (zooms in and out, prints CPU times), `quit`. Each runs in its own frame, once all files are loaded.
//! Copying the view writes `copy.bmp` next to the settings instead of using the clipboard.

use crate::config::Settings;
use eframe::egui::{self, Event, Key, Modifiers, PointerButton, ViewportCommand, pos2, vec2};
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub struct Script {
    commands: VecDeque<String>,
    pointer: egui::Pos2,
    modifiers: Modifiers,
    settle: u32,
    pending: Arc<Mutex<bool>>,
    bench: usize,
    times: Vec<f32>,
}

impl Script {
    pub fn from_env() -> Self {
        let src = std::env::var("GRAPH_DRACULA_SCRIPT").ok().and_then(|p| std::fs::read_to_string(p).ok());
        let commands = src.unwrap_or_default().lines().map(str::to_owned).filter(|l| !l.is_empty()).collect();
        Self { commands, settle: 12, ..Default::default() }
    }

    pub fn feed(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput, busy: bool, settings: &mut Settings) {
        if self.commands.is_empty() {
            return;
        }
        // Real input would disturb the script.
        raw.events.clear();
        raw.focused = true;
        if busy || *self.pending.lock().unwrap() {
            return;
        }
        if self.bench > 0 {
            self.bench -= 1;
            let delta = vec2(0.0, if (self.bench / 40).is_multiple_of(2) { 24.0 } else { -24.0 });
            let (unit, phase) = (egui::MouseWheelUnit::Point, egui::TouchPhase::Move);
            let source = egui::MouseWheelSource::Unknown;
            raw.events.push(Event::MouseWheel { unit, delta, phase, source, modifiers: self.modifiers });
            return;
        }
        if self.settle > 0 {
            self.settle -= 1;
            return;
        }
        let line = self.commands.pop_front().unwrap();
        let mut words = line.split_whitespace();
        let command = words.next().unwrap_or_default();
        let args: Vec<&str> = words.collect();
        let number = |i: usize| args.get(i).and_then(|a| a.parse::<f32>().ok()).unwrap_or(0.0);
        self.settle = 1;
        match command {
            "move" => {
                self.pointer = pos2(number(0), number(1));
                raw.events.push(Event::PointerMoved(self.pointer));
            }
            "down" | "up" => raw.events.push(Event::PointerButton {
                pos: self.pointer,
                button: if args.first() == Some(&"right") { PointerButton::Secondary } else { PointerButton::Primary },
                pressed: command == "down",
                modifiers: self.modifiers,
            }),
            "tap" => raw.events.extend([true, false].map(|pressed| Event::PointerButton {
                pos: self.pointer,
                button: PointerButton::Primary,
                pressed,
                modifiers: self.modifiers,
            })),
            "scroll" => {
                raw.events.push(Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(number(0), number(1)),
                    phase: egui::TouchPhase::Move,
                    source: egui::MouseWheelSource::Unknown,
                    modifiers: self.modifiers,
                });
                self.settle = 20;
            }
            "shift" => {
                self.modifiers.shift = args == ["on"];
                raw.events.push(Event::ModifiersChanged(self.modifiers));
            }
            "set" => match (args.first(), toml::from_str::<Settings>(&format!("{} = {:?}", args[0], args[1]))) {
                (Some(&"theme"), Ok(s)) => settings.theme = s.theme,
                (Some(&"layout"), Ok(s)) => settings.layout = s.layout,
                (_, e) => eprintln!("{line}: {:?}", e.err()),
            },
            "size" => ctx.send_viewport_cmd(ViewportCommand::InnerSize(vec2(number(0), number(1)))),
            "text" => raw.events.push(Event::Text(line[5..].to_owned())),
            "cmd" | "ctrl" | "key" => {
                if let Some(key) = args.first().and_then(|k| Key::from_name(k)) {
                    let cmd = command == "cmd";
                    let mac_cmd = cmd && cfg!(target_os = "macos");
                    // Outside macOS, both are the same key.
                    let ctrl = command == "ctrl" || (cmd && !mac_cmd);
                    let command = cmd || (ctrl && !cfg!(target_os = "macos"));
                    let modifiers = Modifiers { ctrl, command, mac_cmd, ..self.modifiers };
                    raw.events.push(Event::ModifiersChanged(modifiers));
                    // Systems report this one as a wish instead of a key.
                    if cmd && key == Key::C {
                        raw.events.push(Event::Copy);
                    }
                    for pressed in [true, false] {
                        raw.events.push(Event::Key { key, physical_key: None, pressed, repeat: false, modifiers });
                    }
                    raw.events.push(Event::ModifiersChanged(self.modifiers));
                }
            }
            "shot" => {
                *self.pending.lock().unwrap() = true;
                let (path, pending) = (args.join(" "), self.pending.clone());
                ctx.send_viewport_cmd(ViewportCommand::Screenshot(egui::ScreenshotCallback::new(move |image| {
                    save(path.as_ref(), &image);
                    *pending.lock().unwrap() = false;
                })));
            }
            "wait" => self.settle = number(0) as u32,
            "bench" => (self.bench, self.times) = (number(0) as usize, Vec::new()),
            "quit" => ctx.send_viewport_cmd(ViewportCommand::Close),
            other => eprintln!("Unknown script command: {other}"),
        }
    }

    pub fn after_frame(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        if self.bench > 0 {
            self.times.extend(frame.info().cpu_usage.map(|s| s * 1000.0));
        } else if !self.times.is_empty() {
            let mut t = std::mem::take(&mut self.times);
            t.sort_by(f32::total_cmp);
            let at = |q: f32| t[((t.len() - 1) as f32 * q) as usize];
            println!("{} frames, CPU ms: median {:.2}, p95 {:.2}, max {:.2}", t.len(), at(0.5), at(0.95), at(1.0));
        }
        if !self.commands.is_empty() || *self.pending.lock().unwrap() {
            ctx.send_viewport_cmd(ViewportCommand::RequestPaintWhileHidden);
            ctx.request_repaint();
        }
    }
}

pub fn save(path: &std::path::Path, image: &egui::ColorImage) {
    if let Err(e) = std::fs::write(path, bmp(image)) {
        eprintln!("{}: {e}", path.display());
    }
}

fn bmp(image: &egui::ColorImage) -> Vec<u8> {
    let [w, h] = image.resolution();
    let mut out = Vec::with_capacity(54 + w * h * 4);
    out.extend(b"BM");
    for v in [54 + (w * h * 4) as u32, 0, 54, 40, w as u32, (h as u32).wrapping_neg(), 1 | 32 << 16, 0, 0, 0, 0, 0, 0] {
        out.extend(v.to_le_bytes());
    }
    image.pixels().iter().for_each(|p| out.extend([p.b(), p.g(), p.r(), 255]));
    out
}
