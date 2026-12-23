//! The window: tabs, menus, file loading and messages.

use crate::{
    config::{self, Config, Settings},
    doc::Doc,
    gpu::Gpu,
    layout::{self, medium},
    names,
    plots::{self, Env, PlotState},
    theme::{self, Choice, Theme},
};
use eframe::{
    egui::{self, Align, Key, Layout, Modifiers, RichText, Ui, vec2},
    glow,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};

const CONTROLS: [(&str, &str); 11] = [
    ("Left drag", "Pan"),
    ("Right drag", "Zoom to a box"),
    ("Shift + right drag", "Zoom to a range on x only"),
    ("Scroll, pinch", "Zoom at the pointer"),
    ("Shift + scroll", "Zoom x only"),
    ("Sideways scroll", "Pan x"),
    ("On an axis", "All of these act on that axis only"),
    ("Double-click", "Reset the plot or axis"),
    ("Click a channel name", "Edit the channel"),
    ("Click its swatch", "Show or hide the channel"),
    ("Drag its name", "Move the channel to another plot"),
];

enum Body {
    Loading(mpsc::Receiver<Result<Doc, String>>),
    Failed(String),
    Ready(Box<Doc>),
}

struct Tab {
    id: u64,
    path: PathBuf,
    body: Body,
    plots: PlotState,
}

pub struct App {
    tabs: Vec<Tab>,
    active: usize,
    next_id: u64,
    settings: Settings,
    saved: Settings,
    applied: Option<(*const Theme, layout::Layout)>,
    gpu: Arc<Mutex<Gpu>>,
    save_as: Option<String>,
    show_controls: bool,
    toast: Option<(String, f64)>,
    #[cfg(feature = "script")]
    script: crate::script::Script,
}

fn title(path: &Path) -> String {
    path.file_name().unwrap_or_default().to_string_lossy().into_owned()
}

impl App {
    pub fn new(cc: &eframe::CreationContext, files: Vec<PathBuf>, config: Option<PathBuf>) -> Self {
        cc.egui_ctx.set_fonts(theme::fonts());
        // Zooming the interface would fight with zooming the plots.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let settings = Settings::load();
        let mut app = Self {
            tabs: Vec::new(),
            active: 0,
            next_id: 1,
            saved: settings.clone(),
            settings,
            applied: None,
            gpu: Arc::default(),
            save_as: None,
            show_controls: false,
            toast: None,
            #[cfg(feature = "script")]
            script: crate::script::Script::from_env(),
        };
        for f in files {
            app.open(&cc.egui_ctx, f, config.clone());
        }
        app
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf, config: Option<PathBuf>) {
        let path = std::path::absolute(&path).unwrap_or(path);
        let tab = Tab { id: self.next_id, body: load(ctx, &path, config), path, plots: PlotState::default() };
        self.next_id += 1;
        self.tabs.push(tab);
        self.active = self.tabs.len() - 1;
    }

    fn open_dialog(&mut self, ctx: &egui::Context) {
        let files = rfd::FileDialog::new()
            .add_filter("Tables", &["csv", "tsv", "txt", "dat", "log"])
            .add_filter("All files", &["*"])
            .pick_files();
        for f in files.into_iter().flatten() {
            self.open(ctx, f, None);
        }
    }

    fn close(&mut self, i: usize) {
        self.tabs.remove(i);
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
    }

    fn poll(&mut self) {
        for tab in &mut self.tabs {
            let Body::Loading(rx) = &tab.body else { continue };
            tab.body = match rx.try_recv() {
                Ok(Ok(doc)) => {
                    self.settings.remember(&tab.path);
                    Body::Ready(Box::new(doc))
                }
                Ok(Err(e)) => Body::Failed(e),
                Err(mpsc::TryRecvError::Disconnected) => Body::Failed("Loading stopped unexpectedly.".into()),
                Err(mpsc::TryRecvError::Empty) => continue,
            };
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let press = |k| ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, k));
        if press(Key::O) {
            self.open_dialog(ctx);
        }
        if press(Key::Y) {
            self.settings.fit_y ^= true;
        }
        if self.tabs.is_empty() {
            return;
        }
        if press(Key::W) {
            self.close(self.active);
        } else if press(Key::R) {
            self.reload(ctx);
        } else if press(Key::Num0)
            && let Body::Ready(doc) = &mut self.tabs[self.active].body
        {
            plots::reset(doc);
        }
    }

    fn reload(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let config = match &tab.body {
            Body::Ready(d) => d.config.path.clone(),
            _ => None,
        };
        tab.body = load(ctx, &tab.path, config);
        tab.plots = PlotState::default();
    }

    fn top_bar(&mut self, ui: &mut Ui, theme: &Theme) {
        let ctx = ui.ctx().clone();
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            if ui.button("Open").on_hover_text(shortcut("O")).clicked() {
                self.open_dialog(&ctx);
            }
            if !self.settings.layout.metrics().column
                && let Some(Tab { body: Body::Ready(doc), plots, .. }) = self.tabs.get_mut(self.active)
                && doc.x.is_some()
            {
                names::menu(doc, plots, ui, theme, "Channels", true);
            }
            if !self.tabs.is_empty() {
                let (line, _) = ui.allocate_exact_size(vec2(13.0, 16.0), egui::Sense::hover());
                ui.painter().vline(line.center().x, line.y_range(), egui::Stroke::new(1.0, theme.surface1));
            }
            let mut close = None;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.menus(ui, theme);
                if let Some(Tab { body: Body::Ready(doc), .. }) = self.tabs.get(self.active) {
                    status(doc, ui, theme);
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    egui::ScrollArea::horizontal()
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            for (i, tab) in self.tabs.iter().enumerate() {
                                let on = i == self.active;
                                let name = RichText::new(title(&tab.path)).font(medium(13.0)).color(if on {
                                    theme.text
                                } else {
                                    theme.overlay
                                });
                                let r = ui.button(name).on_hover_text(tab.path.display().to_string());
                                if r.clicked() {
                                    self.active = i;
                                }
                                let cross = RichText::new("×").color(theme.overlay);
                                if r.middle_clicked() || (on && ui.button(cross).clicked()) {
                                    close = Some(i);
                                }
                            }
                        });
                });
            });
            if let Some(i) = close {
                self.close(i);
            }
        });
    }

    /// Laid out from the right.
    fn menus(&mut self, ui: &mut Ui, theme: &Theme) {
        if ui.button("?").on_hover_text("Controls").clicked() {
            self.show_controls ^= true;
        }
        ui.menu_button("View", |ui| {
            ui.spacing_mut().button_padding.x = 6.0;
            ui.label(RichText::new("Layout").color(theme.overlay));
            for (l, name, what) in layout::Layout::ALL {
                ui.radio_value(&mut self.settings.layout, l, name).on_hover_text(what);
            }
            ui.separator();
            ui.checkbox(&mut self.settings.fit_y, "Fit y to visible x range").on_hover_text(shortcut("Y"));
            if let Some(Tab { body: Body::Ready(doc), .. }) = self.tabs.get_mut(self.active)
                && ui.button("Reset zoom").on_hover_text(shortcut("0")).clicked()
            {
                plots::reset(doc);
            }
            ui.separator();
            ui.label(RichText::new("Catppuccin").color(theme.overlay));
            for (c, name) in Choice::ALL {
                ui.radio_value(&mut self.settings.theme, c, name);
            }
        });
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let Body::Ready(doc) = &mut tab.body else { return };
        let mut apply = None;
        let mut reload = false;
        let auto = doc.config == Config::default();
        let label = if auto { "Config: automatic".to_owned() } else { format!("Config: {}", doc.config.name) };
        ui.menu_button(label, |ui| {
            if ui.radio(auto, "Automatic").clicked() {
                apply = Some(Config::default());
            }
            for c in &doc.configs {
                let on = doc.config.path == c.path && !auto;
                if ui
                    .radio(on, &c.name)
                    .on_hover_text(c.path.as_ref().map_or(String::new(), |p| p.display().to_string()))
                    .clicked()
                {
                    apply = Some(c.clone());
                }
            }
            ui.separator();
            if ui.button("Save view as config …").clicked() {
                let stem = Path::new(&doc.file).file_stem().unwrap_or_default().to_string_lossy().into_owned();
                self.save_as = Some(if auto { stem } else { doc.config.name.clone() });
            }
            if ui.button("Open config folder").clicked() {
                let _ = std::fs::create_dir_all(config::config_dir());
                reveal(&config::config_dir());
            }
            reload = ui.button("Reload file and configs").on_hover_text(shortcut("R")).clicked();
        });
        if let Some(c) = apply {
            // The format may be part of the config, so read the file again if it differs.
            if c.csv == doc.config.csv {
                doc.apply(c);
            } else if let Some(p) = c.path {
                tab.body = load(ui.ctx(), &tab.path, Some(p));
            }
            tab.plots = PlotState::default();
        } else if reload {
            self.reload(&ui.ctx().clone());
        }
    }

    fn save_dialog(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(name) = &mut self.save_as else { return };
        let Some(Tab { body: Body::Ready(doc), .. }) = self.tabs.get_mut(self.active) else { return };
        let mut done = false;
        let mut save = false;
        let safe: String = name.trim().chars().map(|c| if r#"/\:*?"<>|"#.contains(c) { '_' } else { c }).collect();
        // Saving under the current name updates that file, wherever it is.
        let target = match &doc.config.path {
            Some(p) if doc.config.name == name.trim() => p.clone(),
            _ => config::config_dir().join(format!("{safe}.toml")),
        };
        let modal = egui::Modal::new(egui::Id::unique("save")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading("Save view as config");
            ui.add_space(4.0);
            ui.label("Used automatically for files that have the same columns.");
            ui.add_space(6.0);
            let edit = ui.add(egui::TextEdit::singleline(name).desired_width(f32::INFINITY));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                save = true;
            } else if !edit.has_focus() && ctx.memory(|m| m.focused().is_none()) {
                edit.request_focus();
            }
            if target.exists() {
                let file = title(&target);
                ui.colored_label(
                    theme.warning(),
                    format!("{file} exists and will be replaced, including its comments."),
                );
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                save |= ui.add_enabled(!safe.is_empty(), egui::Button::new("Save")).clicked();
                done = ui.button("Cancel").clicked();
            });
        });
        if save && !safe.is_empty() {
            let mut c = doc.to_config(name.trim());
            let text = match c.save(&target) {
                Ok(()) => {
                    c.path = Some(target.clone());
                    doc.config = c;
                    (doc.configs, _) = config::available(Some(&doc.path));
                    format!("Saved {}", target.display())
                }
                Err(e) => format!("Could not save {}: {e}", target.display()),
            };
            self.toast = Some((text, ctx.input(|i| i.time) + 4.0));
            done = true;
        }
        if done || modal.should_close() {
            self.save_as = None;
        }
    }

    fn overlays(&mut self, ctx: &egui::Context, theme: &Theme) {
        self.save_dialog(ctx, theme);
        let window = egui::Window::new("Controls").open(&mut self.show_controls).resizable(false).collapsible(false);
        window.pivot(egui::Align2::CENTER_CENTER).default_pos(ctx.content_rect().center()).show(ctx, |ui| {
            egui::Grid::new("controls").num_columns(2).spacing(vec2(18.0, 6.0)).show(ui, |ui| {
                for (keys, what) in CONTROLS {
                    ui.colored_label(theme.text, keys);
                    ui.label(what);
                    ui.end_row();
                }
            });
        });
        if let Some((text, until)) = &self.toast {
            let left = until - ctx.input(|i| i.time);
            if left <= 0.0 {
                self.toast = None;
            } else {
                egui::Area::new(egui::Id::unique("toast")).anchor(egui::Align2::CENTER_BOTTOM, vec2(0.0, -44.0)).show(
                    ctx,
                    |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| ui.label(text));
                    },
                );
                ctx.request_repaint_after_secs(left as f32);
            }
        }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let r = ctx.content_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            p.rect_filled(r, 0.0, theme.crust.gamma_multiply(0.8));
            p.text(
                r.center(),
                egui::Align2::CENTER_CENTER,
                "Drop to open",
                egui::FontId::proportional(22.0),
                theme.text,
            );
        }
    }

    fn welcome(&mut self, ui: &mut Ui, theme: &Theme) {
        let mut pick = None;
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.28);
            ui.label(RichText::new("Graph Dracula").font(layout::semibold(28.0)).color(theme.accent()));
            ui.add_space(6.0);
            ui.label("Drop CSV files here, or");
            ui.add_space(6.0);
            if ui.add(egui::Button::new("Open files …").fill(theme.surface0)).clicked() {
                self.open_dialog(&ui.ctx().clone());
            }
            if !self.settings.recent.is_empty() {
                ui.add_space(22.0);
                ui.label(RichText::new("Recent").color(theme.overlay));
                for p in &self.settings.recent {
                    if ui.add(egui::Button::new(title(p)).frame(false)).on_hover_text(p.display().to_string()).clicked()
                    {
                        pick = Some(p.clone());
                    }
                }
            }
        });
        if let Some(p) = pick {
            self.open(&ui.ctx().clone(), p, None);
        }
    }
}

fn load(ctx: &egui::Context, path: &Path, config: Option<PathBuf>) -> Body {
    let (tx, rx) = mpsc::channel();
    let (ctx, path) = (ctx.clone(), path.to_owned());
    std::thread::spawn(move || {
        let _ = tx.send(Doc::open(&path, config.as_deref()));
        ctx.request_repaint();
    });
    Body::Loading(rx)
}

fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") { format!("⌘{key}") } else { format!("Ctrl+{key}") }
}

fn reveal(dir: &Path) {
    let tool = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(tool).arg(dir).spawn();
}

/// What is known about the file, laid out from the right.
fn status(doc: &Doc, ui: &mut Ui, theme: &Theme) {
    let f = &doc.table.format;
    let delimiter = match f.delimiter {
        b'\t' => "tab".into(),
        b' ' => "space".into(),
        c => format!("“{}”", c as char),
    };
    let mut parts = vec![
        format!("{} rows", crate::axis::grouped(doc.table.rows as f64, 0)),
        format!("{} columns", doc.columns.len()),
        format!("{delimiter} separated"),
    ];
    if f.decimal == b',' {
        parts.push("decimal comma".into());
    }
    if !f.header {
        parts.push("no header".into());
    }
    if f.encoding != "UTF-8" {
        parts.push(f.encoding.into());
    }
    if let Some(crate::axis::XKind::Time { offset, dated: true, .. }) =
        doc.x.as_ref().filter(|x| x.zoned).map(|x| x.kind)
    {
        let (h, m) = (offset.abs() / 60, offset.abs() % 60);
        parts.push(format!("UTC{}{h:02}:{m:02}", if offset < 0 { '-' } else { '+' }));
    }
    parts.push(format!("loaded in {} ms", doc.load_time.as_millis()));
    let faint = |t: String| egui::Label::new(RichText::new(t).size(12.0).color(theme.overlay));
    ui.add_space(8.0);
    ui.add(faint(parts[0].clone())).on_hover_text(parts.join("\n"));
    let mut notes: Vec<&str> = doc.messages.iter().map(String::as_str).collect();
    notes.extend(doc.x.as_ref().and_then(|x| x.note.as_deref()));
    if let Some(first) = notes.first() {
        let more = if notes.len() > 1 { format!("  (+{})", notes.len() - 1) } else { String::new() };
        let line = first.lines().next().unwrap_or_default();
        let text = RichText::new(format!("{line}{more}")).size(12.0).color(theme.warning());
        ui.add_space(8.0);
        ui.scope(|ui| {
            // The tabs come next and need room, too.
            ui.set_max_width(ui.available_width() * 0.6);
            ui.add(egui::Label::new(text).truncate()).on_hover_text(notes.join("\n"));
        });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let system_dark = ctx.input(|i| i.raw.system_theme) != Some(egui::Theme::Light);
        let theme = self.settings.theme.theme(system_dark);
        let layout = self.settings.layout;
        if self.applied != Some((std::ptr::from_ref(theme), layout)) {
            theme.apply(&ctx, layout);
            self.applied = Some((theme, layout));
        }
        self.poll();
        for f in ctx.input(|i| i.raw.dropped_files.clone()) {
            self.open(&ctx, f.path().to_owned(), None);
        }
        self.shortcuts(&ctx);

        let window = layout.tones(theme).window;
        let bar = egui::Frame::new().fill(window).inner_margin(egui::Margin::symmetric(8, 5));
        egui::Panel::top("top").frame(bar).show_separator_line(false).show(ui, |ui| self.top_bar(ui, theme));
        self.overlays(&ctx, theme);
        if self.tabs.is_empty() {
            let frame = egui::Frame::new().fill(window);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| self.welcome(ui, theme));
        } else {
            let env =
                Env { theme, gpu: &self.gpu, fit_y: self.settings.fit_y, layout, doc_id: self.tabs[self.active].id };
            let tab = &mut self.tabs[self.active];
            let mut column = self.settings.names_width.unwrap_or(names::COLUMN);
            let frame = egui::Frame::new().fill(window);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| match &mut tab.body {
                Body::Loading(_) => {
                    ui.centered_and_justified(|ui| ui.add(egui::Spinner::new().size(28.0).color(theme.accent())));
                }
                Body::Failed(e) => {
                    ui.centered_and_justified(|ui| {
                        ui.colored_label(theme.error(), format!("{}\n{e}", tab.path.display()))
                    });
                }
                Body::Ready(doc) if doc.x.is_none() => names::choose_x(doc, ui, theme),
                Body::Ready(doc) => plots::show(doc, &mut tab.plots, ui, &env, &mut column),
            });
            if column != self.settings.names_width.unwrap_or(names::COLUMN) {
                self.settings.names_width = Some(column);
            }
            if let Some(e) = self.gpu.lock().ok().and_then(|g| g.error.clone()) {
                self.toast = Some((format!("The plot renderer failed: {e}"), f64::INFINITY));
            }
        }
        // Not in every frame of a drag.
        if self.settings != self.saved && !ctx.input(|i| i.pointer.any_down()) {
            self.settings.save();
            self.saved = self.settings.clone();
        }
        #[cfg(feature = "script")]
        self.script.after_frame(&ctx, _frame);
    }

    fn on_exit(&mut self, _: Option<&glow::Context>) {
        self.settings.save();
    }

    #[cfg(feature = "script")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let busy = self.tabs.iter().any(|t| matches!(t.body, Body::Loading(_)));
        self.script.feed(ctx, raw, busy, &mut self.settings);
    }
}
