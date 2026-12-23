//! The window: tabs, menus, file loading and messages.

use crate::{
    config::{self, Config, Settings},
    doc::{Doc, Failure, Open},
    gpu::Gpu,
    layout::{self, medium},
    names,
    plots::{self, Env, PlotState},
    theme::{self, Choice, Theme},
    watch::{Stamp, Watch},
};
use eframe::{
    egui::{self, Align, Align2, Button, Color32, FontId, Key, Layout, Modifiers, RichText, Sense, Ui, pos2, vec2},
    glow,
};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};
use web_time::Instant;

/// In a web page, which has no folders, and whose browser keeps some shortcuts for itself.
const WEB: bool = cfg!(target_arch = "wasm32");

const MOUSE: [(&str, &str); 8] = [
    ("Scroll, pinch", "Zoom at the pointer"),
    ("Drag, sideways scroll", "Pan"),
    ("Right drag, Shift + left drag", "Zoom to a range of x"),
    ("⌘ + drag", "Zoom to a box"),
    ("Double-click", "Reset"),
    ("Any of these on an axis", "Only that axis"),
    ("Click a name, its swatch", "Edit or hide the channel"),
    ("Drag a name", "Move it to another plot"),
];
const KEYS: [(&str, &str); 8] = [
    ("O", "Open files"),
    ("W", "Close the file"),
    ("R", "Reload the file and configs"),
    ("S", "Save the view as a config"),
    ("C", "Copy the view as an image"),
    ("Y", "Fit y to the visible range"),
    ("0", "Reset the zoom"),
    ("⇥", "Next file, with Shift the previous one"),
];

/// A file may have several tables, such as the sheets of a workbook.
type Loaded = mpsc::Receiver<(Stamp, Result<Vec<Doc>, Failure>)>;

enum Body {
    Loading(Instant, Loaded),
    Failed(String),
    Ready(Box<Doc>),
}

struct Tab {
    id: u64,
    path: PathBuf,
    /// The table in the file that this shows, once it is known.
    part: Option<String>,
    /// The file has others, too.
    several: bool,
    body: Body,
    plots: PlotState,
    /// The config from the command line.
    config: Option<PathBuf>,
    /// The file as it was when it was read.
    stamp: Stamp,
    /// Reading the changed file has failed, which was reported.
    failing: bool,
    /// The changed file while it is read, and the revision of the document at that time.
    next: Option<(u64, Loaded)>,
}

impl Tab {
    fn new(id: u64, path: PathBuf, config: Option<PathBuf>, body: Body) -> Self {
        let plots = PlotState::default();
        Self { id, path, part: None, several: false, body, plots, config, stamp: None, failing: false, next: None }
    }

    /// The name of its sheet, if the file has several.
    fn sheet(&self) -> Option<&str> {
        self.part.as_ref().filter(|_| self.several).and_then(|p| p.rsplit('/').next())
    }

    fn title(&self) -> String {
        let file = title(&self.path);
        self.sheet().map_or(file.clone(), |s| format!("{file} · {s}"))
    }

    fn first_open(&self) -> Open {
        self.config.clone().map_or(Open::Matching, Open::Config)
    }
}

/// Steps to a picture of the view.
#[derive(Default, PartialEq)]
enum Copying {
    #[default]
    No,
    /// Menus need one frame to close.
    Soon,
    /// The view is drawn without the pointer's traces, and the renderer is asked for it.
    Now,
    /// It may take a later frame, so the view stays like that until the picture is there.
    Waiting,
}

impl Copying {
    fn is_clean(&self) -> bool {
        matches!(self, Self::Now | Self::Waiting)
    }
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
    watch: Watch,
    copying: Copying,
    /// The finished picture comes from the renderer.
    picture: Arc<Mutex<Option<egui::ColorImage>>>,
    logo: egui::TextureHandle,
    window_title: String,
    size: Option<[f32; 2]>,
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
            watch: Watch::new(&cc.egui_ctx),
            copying: Copying::No,
            picture: Arc::default(),
            logo: logo(&cc.egui_ctx),
            window_title: String::new(),
            size: None,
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
        if let Some(i) = self.tabs.iter().position(|t| t.path == path) {
            self.active = i;
            // Sheets that were closed come back.
            if !self.tabs[i].several {
                return;
            }
        }
        let how = config.clone().map_or(Open::Matching, Open::Config);
        let body = Body::Loading(Instant::now(), load(ctx, &path, None, how));
        self.tabs.push(Tab::new(self.next_id, path, config, body));
        self.next_id += 1;
        self.active = self.tabs.len() - 1;
    }

    /// Shows the tables of a file in place of the tab that waited for them. Returns how many tabs these are.
    fn arrive(&mut self, i: usize, stamp: Stamp, mut docs: Vec<Doc>) -> usize {
        let old = self.tabs.remove(i);
        self.settings.remember(&old.path);
        docs.retain(|d| !self.tabs.iter().any(|t| t.path == old.path && t.part == d.part));
        let count = docs.len();
        for (k, doc) in docs.into_iter().enumerate() {
            let id = if k == 0 { old.id } else { self.next_id };
            self.next_id += (k > 0) as u64;
            let (part, several) = (doc.part.clone(), doc.several || old.several);
            let tab = Tab::new(id, old.path.clone(), old.config.clone(), Body::Ready(Box::new(doc)));
            self.tabs.insert(i + k, Tab { part, several, stamp, ..tab });
        }
        if self.active > i {
            self.active = self.active + count - 1;
        } else if self.active == i && count == 0 {
            self.active = self.tabs.iter().position(|t| t.path == old.path).unwrap_or(0);
        }
        count
    }

    #[cfg(target_arch = "wasm32")]
    fn open_dialog(&mut self, ctx: &egui::Context) {
        crate::web::pick(ctx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_dialog(&mut self, ctx: &egui::Context) {
        let files = rfd::FileDialog::new()
            .add_filter("Tables", &crate::formats::ENDINGS)
            .add_filter("All files", &["*"])
            .pick_files();
        for f in files.into_iter().flatten() {
            self.open(ctx, f, None);
        }
    }

    fn close(&mut self, i: usize) {
        let _tab = self.tabs.remove(i);
        #[cfg(target_arch = "wasm32")]
        if self.tabs.iter().all(|t| t.path != _tab.path) {
            crate::web::forget(&_tab.path);
        }
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut next = 0;
        while let Some(tab) = self.tabs.get_mut(next) {
            next += 1;
            let Body::Loading(_, rx) = &tab.body else { continue };
            tab.body = match rx.try_recv() {
                Ok((stamp, Ok(docs))) => {
                    next += self.arrive(next - 1, stamp, docs);
                    next -= 1;
                    continue;
                }
                Ok((stamp, Err(e))) => {
                    // What could not be read is worth another try even without a change.
                    tab.stamp = stamp.filter(|_| !e.unreadable);
                    // The start page should not offer what is gone.
                    self.settings.recent.retain(|p| stamp.is_some() || *p != tab.path);
                    Body::Failed(e.text)
                }
                Err(mpsc::TryRecvError::Disconnected) => Body::Failed("Loading stopped unexpectedly.".into()),
                Err(mpsc::TryRecvError::Empty) => continue,
            };
        }
        self.follow_changes(ctx);
    }

    /// Reads files again that were written since, and keeps the view.
    fn follow_changes(&mut self, ctx: &egui::Context) {
        let changed = self.watch.changed();
        let mut arrived = Vec::new();
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let how = tab.first_open();
            if matches!(tab.body, Body::Loading(..)) {
                continue;
            }
            // The channels must not change under an open editor or a dragged name.
            let busy = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
            if !tab.plots.names.is_idle() || busy {
                continue;
            }
            let revision = if let Body::Ready(doc) = &tab.body { doc.revision } else { 0 };
            let Some((started, rx)) = &tab.next else {
                if changed.contains(&tab.path) {
                    let how = if let Body::Ready(d) = &tab.body { Open::Again(Box::new(d.arrangement())) } else { how };
                    tab.next = Some((revision, load(ctx, &tab.path, tab.part.clone(), how)));
                }
                continue;
            };
            let result = match rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => continue,
                // Changes from the meantime would be lost, so this has to start over.
                Ok(_) if *started != revision => None,
                r => r.ok(),
            };
            tab.next = None;
            let Some((stamp, new)) = result else { continue };
            if !new.as_ref().is_err_and(|e| e.unreadable) {
                tab.stamp = stamp;
            }
            match (new, &mut tab.body) {
                (Ok(new), Body::Ready(doc)) => {
                    let Some(mut new) = new.into_iter().next() else { continue };
                    tab.plots.land(doc);
                    tab.plots.focus = None;
                    new.resume(doc);
                    **doc = new;
                    tab.failing = false;
                }
                (Ok(new), _) => arrived.push((i, stamp, new)),
                (Err(e), Body::Ready(_)) => {
                    if !std::mem::replace(&mut tab.failing, true) {
                        let text = format!("Could not reload {}: {}", tab.title(), e.text);
                        self.toast = Some((text, ctx.input(|i| i.time) + 4.0));
                    }
                }
                (Err(e), body) => *body = Body::Failed(e.text),
            }
        }
        for (i, stamp, docs) in arrived.into_iter().rev() {
            self.arrive(i, stamp, docs);
        }
        let idle = |t: &&Tab| t.next.is_none() && !matches!(t.body, Body::Loading(..));
        self.watch.set(self.tabs.iter().filter(idle).map(|t| (t.path.clone(), t.stamp)).collect());
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.save_as.is_some() || self.show_controls {
            return;
        }
        let press = |k| ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, k));
        if press(Key::O) {
            self.open_dialog(ctx);
        }
        if self.tabs.is_empty() {
            return;
        }
        let count = self.tabs.len();
        if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL | Modifiers::SHIFT, Key::Tab)) {
            self.active = (self.active + count - 1) % count;
        } else if ctx.input_mut(|i| i.consume_key(Modifiers::CTRL, Key::Tab)) {
            self.active = (self.active + 1) % count;
        }
        if press(Key::W) {
            self.close(self.active);
        } else if !WEB && press(Key::R) {
            self.reload(ctx);
        } else if press(Key::Y) {
            self.toggle_fit();
            let text = if self.settings.fit_y { "y fits the visible range" } else { "y fits all the data" };
            self.toast = Some((text.into(), ctx.input(|i| i.time) + 1.5));
        } else if let Tab { body: Body::Ready(doc), plots, .. } = &mut self.tabs[self.active]
            && doc.x.is_some()
        {
            if press(Key::Num0) {
                plots::reset(doc, plots);
            } else if !WEB && press(Key::S) {
                self.save_as = Some(config_name(doc));
            }
            // In a text field, this copies the text.
            let copy = |i: &egui::InputState| i.events.contains(&egui::Event::Copy);
            if ctx.input(copy) && ctx.memory(|m| m.focused().is_none()) {
                self.copying = Copying::Soon;
            }
        }
    }

    fn toggle_fit(&mut self) {
        self.settings.fit_y ^= true;
        if let Some(Tab { body: Body::Ready(doc), plots, .. }) = self.tabs.get_mut(self.active) {
            plots::free_y(doc, plots);
        }
    }

    /// Takes a picture of `view` in this frame, and puts the last one on the clipboard.
    fn copy_picture(&mut self, ctx: &egui::Context, view: egui::Rect) {
        match self.copying {
            Copying::No => {}
            Copying::Waiting => ctx.request_repaint(),
            Copying::Soon => {
                self.copying = Copying::Now;
                egui::Popup::close_all(ctx);
                ctx.request_repaint();
            }
            Copying::Now => {
                self.copying = Copying::Waiting;
                let (slot, ctx2, scale) = (self.picture.clone(), ctx.clone(), ctx.pixels_per_point());
                let done = move |image: Arc<egui::ColorImage>| {
                    *slot.lock().unwrap() = Some(image.region(&view, Some(scale)));
                    ctx2.request_repaint();
                };
                ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(done)));
            }
        }
        if let Some(image) = self.picture.lock().unwrap().take() {
            self.copying = Copying::No;
            // A script should not touch the clipboard of whoever runs it.
            #[cfg(feature = "script")]
            crate::script::save(&config::dir().join("copy.bmp"), &image);
            #[cfg(not(feature = "script"))]
            ctx.copy_image(image);
            self.toast = Some(("Copied the view as an image".into(), ctx.input(|i| i.time) + 2.0));
        }
    }

    fn reload(&mut self, ctx: &egui::Context) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let how = match &tab.body {
            Body::Ready(d) => d.config.path.clone().map_or(Open::Matching, Open::Config),
            _ => tab.first_open(),
        };
        tab.body = Body::Loading(Instant::now(), load(ctx, &tab.path, tab.part.clone(), how));
        (tab.plots, tab.next) = (PlotState::default(), None);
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
                                // The name of the file is on the first of its sheets.
                                let beside = i > 0 && self.tabs[i - 1].path == tab.path;
                                let sheet = tab.sheet().filter(|_| beside).map(str::to_owned);
                                let name = sheet.unwrap_or_else(|| tab.title());
                                let name = RichText::new(name).font(medium(13.0)).color(if on {
                                    theme.text
                                } else {
                                    theme.subtext
                                });
                                let r = ui.button(name).on_hover_text(tab.path.display().to_string());
                                if r.clicked() {
                                    self.active = i;
                                }
                                let cross = RichText::new("×").color(theme.overlay);
                                let hint = if WEB { "Close".into() } else { shortcut("W") };
                                if r.middle_clicked() || (on && ui.button(cross).on_hover_text(hint).clicked()) {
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
            self.show_controls = true;
        }
        ui.menu_button("View", |ui| {
            ui.set_width(228.0);
            heading(ui, theme, "Layout");
            for (l, name, what) in layout::Layout::ALL {
                if choice(ui, self.settings.layout == l, name).on_hover_text(what).clicked() {
                    self.settings.layout = l;
                }
            }
            if let Some(Tab { body: Body::Ready(doc), plots, .. }) = self.tabs.get_mut(self.active)
                && doc.x.is_some()
            {
                ui.separator();
                let reset = ui.add(Button::new("Reset zoom").shortcut_text(shortcut("0"))).clicked();
                if reset {
                    plots::reset(doc, plots);
                }
                let mark = if self.settings.fit_y { "✓ " } else { "" };
                let fit = Button::new(format!("{mark}Fit y to visible range")).shortcut_text(shortcut("Y"));
                let what = "The y axes follow the part of the data that is in view";
                if ui.add(fit).on_hover_text(what).clicked() {
                    self.toggle_fit();
                }
                if ui.add(Button::new("Copy as image").shortcut_text(shortcut("C"))).clicked() {
                    self.copying = Copying::Soon;
                }
            }
            ui.separator();
            heading(ui, theme, "Theme");
            for (c, name) in Choice::ALL {
                let r = choice(ui, self.settings.theme == c, name);
                let dark = ui.input(|i| i.raw.system_theme) != Some(egui::Theme::Light);
                sample(ui, c.theme(dark), r.rect);
                if r.clicked() {
                    self.settings.theme = c;
                }
            }
        });
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let Body::Ready(doc) = &mut tab.body else { return };
        let mut apply = None;
        let mut reload = false;
        let auto = doc.config == Config::default();
        if WEB && doc.configs.is_empty() {
            return;
        }
        let label = if auto { "Config: automatic".to_owned() } else { format!("Config: {}", doc.config.name) };
        ui.menu_button(label, |ui| {
            ui.set_min_width(210.0);
            if choice(ui, auto, "Automatic").clicked() {
                apply = Some(Config::default());
            }
            for c in &doc.configs {
                let on = doc.config.path == c.path && !auto;
                if choice(ui, on, &c.name)
                    .on_hover_text(c.path.as_ref().map_or(String::new(), |p| p.display().to_string()))
                    .clicked()
                {
                    apply = Some(c.clone());
                }
            }
            if WEB {
                return;
            }
            ui.separator();
            if ui.add(Button::new("Save view as config …").shortcut_text(shortcut("S"))).clicked() {
                self.save_as = Some(config_name(doc));
            }
            if ui.button("Open config folder").clicked() {
                let _ = std::fs::create_dir_all(config::config_dir());
                reveal(&config::config_dir());
            }
            reload = ui.add(Button::new("Reload file and configs").shortcut_text(shortcut("R"))).clicked();
        });
        if let Some(c) = apply {
            // The format may be part of the config, so read the file again if it differs.
            if c.csv == doc.config.csv {
                doc.apply(c);
            } else if let Some(p) = c.path {
                tab.body = Body::Loading(Instant::now(), load(ui.ctx(), &tab.path, tab.part.clone(), Open::Config(p)));
            }
            (tab.plots, tab.next) = (PlotState::default(), None);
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
        let modal = dialog(ctx, "save").show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(RichText::new("Save view as config").font(layout::semibold(16.0)).color(theme.text));
            ui.add_space(2.0);
            ui.label("Used automatically for files that have the same columns.");
            ui.add_space(10.0);
            let field = egui::TextEdit::singleline(name).margin(vec2(10.0, 6.0)).hint_text("Name");
            let edit = ui.add(field.desired_width(f32::INFINITY));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                save = true;
            } else if !edit.has_focus() && ctx.memory(|m| m.focused().is_none()) {
                edit.request_focus();
            }
            if target.exists() {
                let file = title(&target);
                ui.add_space(4.0);
                ui.colored_label(
                    theme.warning(),
                    format!("{file} exists and will be replaced, including its comments."),
                );
            }
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                save |= ui.add_enabled(!safe.is_empty(), primary(theme, "Save")).clicked();
                done = ui.add(Button::new("Cancel").min_size(vec2(72.0, 28.0))).clicked();
            });
        });
        if save && !safe.is_empty() {
            let mut c = doc.to_config(name.trim());
            let text = match c.save(&target) {
                Ok(()) => {
                    c.path = Some(target.clone());
                    doc.config = c;
                    // A reload that is under way still has the old config.
                    doc.revision += 1;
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
        if self.show_controls {
            let modal = dialog(ctx, "controls").show(ctx, |ui| {
                ui.set_width(430.0);
                let keys = KEYS.iter().filter(|(k, _)| !WEB || "OCY0".contains(k)).map(|(k, what)| {
                    let key = if *k == "⇥" { "Ctrl + Tab".to_owned() } else { shortcut(k) };
                    (key, *what)
                });
                let keys: Vec<_> = keys.collect();
                let mouse = MOUSE.map(|(k, what)| (if is_mac() { k.to_owned() } else { k.replace('⌘', "Ctrl") }, what));
                for (n, (name, rows)) in [("Mouse", &mouse[..]), ("Keyboard", &keys[..])].into_iter().enumerate() {
                    ui.add_space(if n > 0 { 14.0 } else { 0.0 });
                    ui.label(RichText::new(name).font(layout::semibold(15.0)).color(theme.text));
                    ui.add_space(4.0);
                    egui::Grid::new(name).num_columns(2).min_col_width(190.0).spacing(vec2(18.0, 5.0)).show(ui, |ui| {
                        for (keys, what) in rows {
                            ui.colored_label(theme.text, keys);
                            ui.label(*what);
                            ui.end_row();
                        }
                    });
                }
            });
            self.show_controls = !modal.should_close();
        }
        if let Some((text, until)) = self.toast.as_ref().filter(|_| !self.copying.is_clean()) {
            let left = until - ctx.input(|i| i.time);
            if left <= 0.0 {
                self.toast = None;
            } else {
                egui::Area::new(egui::Id::unique("toast")).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -56.0)).show(
                    ctx,
                    |ui| {
                        let frame = egui::Frame::popup(ui.style()).inner_margin(egui::Margin::symmetric(14, 8));
                        frame.show(ui, |ui| ui.colored_label(theme.text, text));
                    },
                );
                ctx.request_repaint_after_secs(left as f32);
            }
        }
        if ctx.input(|i| !i.raw.hovered_files.is_empty()) {
            let r = ctx.content_rect();
            let p = ctx.layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::unique("drop")));
            p.rect_filled(r, 0.0, theme.crust.gamma_multiply(0.85));
            let edge = egui::Stroke::new(2.0, theme.accent());
            p.rect(r.shrink(14.0), 14.0, theme.accent().gamma_multiply(0.06), edge, egui::StrokeKind::Inside);
            p.text(r.center(), Align2::CENTER_CENTER, "Drop to open", layout::semibold(22.0), theme.text);
        }
    }

    fn welcome(&mut self, ui: &mut Ui, theme: &Theme) {
        const ROW: f32 = 30.0;
        let mut pick = None;
        #[cfg(target_arch = "wasm32")]
        let (heading, files) = ("Samples", crate::web::samples());
        #[cfg(not(target_arch = "wasm32"))]
        let (heading, files) = ("Recent", self.settings.recent.clone());
        let rows = files.len() as f32;
        let height = 236.0 + if rows > 0.0 { 44.0 + rows * ROW } else { 0.0 } + if WEB { 54.0 } else { 0.0 };
        ui.vertical_centered(|ui| {
            ui.add_space(((ui.available_height() - height) * 0.42).max(8.0));
            ui.add(egui::Image::new(&self.logo).fit_to_exact_size(vec2(88.0, 88.0)));
            ui.add_space(4.0);
            ui.label(RichText::new("Graph Dracula").font(layout::semibold(28.0)).color(theme.text));
            ui.add_space(2.0);
            ui.label("Drop CSV, Excel, Parquet and other files here to plot them");
            if WEB {
                ui.label("They stay on your computer");
            }
            ui.add_space(14.0);
            if ui.add(primary(theme, "Open files …")).on_hover_text(shortcut("O")).clicked() {
                self.open_dialog(&ui.ctx().clone());
            }
            if rows > 0.0 {
                ui.add_space(26.0);
                ui.label(RichText::new(heading).font(medium(12.0)).color(theme.overlay));
                ui.add_space(2.0);
            }
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                for p in &files {
                    let (row, r) = ui.allocate_exact_size(vec2(440.0, ROW), Sense::click());
                    if r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                        pick = Some(p.clone());
                    }
                    if ui.rect_contains_pointer(row) {
                        ui.painter().rect_filled(row, 6.0, theme.surface0);
                    }
                    let name = names::cut(ui, title(p), medium(13.0), theme.text, 260.0);
                    let at = |x: f32, g: &egui::Galley| pos2(x, row.center().y - g.size().y / 2.0);
                    let room = row.width() - name.size().x - 44.0;
                    ui.painter().galley(at(row.left() + 12.0, &name), name, theme.text);
                    let folder = p.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
                    let folder = names::cut(ui, folder.into_owned(), FontId::proportional(12.0), theme.overlay, room);
                    ui.painter().galley(at(row.right() - 12.0 - folder.size().x, &folder), folder, theme.overlay);
                }
                if WEB {
                    ui.add_space(18.0);
                    links(ui);
                }
            });
        });
        if let Some(p) = pick {
            self.open(&ui.ctx().clone(), p, None);
        }
    }
}

/// Says why a file did not open. Returns whether to try again and whether to close it.
fn failure(ui: &mut Ui, theme: &Theme, path: &Path, reason: &str) -> (bool, bool) {
    let (mut again, mut close) = (false, false);
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.34);
        let head = format!("{} did not open", title(path));
        ui.label(RichText::new(head).font(layout::semibold(20.0)).color(theme.text));
        ui.add_space(4.0);
        ui.colored_label(theme.error(), reason);
        ui.label(RichText::new(path.display().to_string()).size(12.0).color(theme.overlay));
        ui.add_space(14.0);
        // Centred by hand, as a row does not know its width in advance.
        ui.allocate_ui(vec2(if WEB { 80.0 } else { 168.0 }, 28.0), |ui| {
            ui.horizontal(|ui| {
                close = ui.add(Button::new("Close").min_size(vec2(80.0, 28.0)).fill(theme.surface0)).clicked();
                if !WEB {
                    again = ui.add(primary(theme, "Try again").min_size(vec2(80.0, 28.0))).clicked();
                }
            });
        });
    });
    (again, close)
}

/// Where the page comes from.
fn links(ui: &mut Ui) {
    let links = [
        ("Desktop app", concat!(env!("CARGO_PKG_REPOSITORY"), "/releases")),
        ("Source code", env!("CARGO_PKG_REPOSITORY")),
        ("Licenses", "licenses.txt"),
    ];
    ui.allocate_ui(vec2(250.0, 20.0), |ui| {
        ui.columns(links.len(), |columns| {
            for (ui, (text, url)) in columns.iter_mut().zip(links) {
                let link = egui::Hyperlink::from_label_and_url(RichText::new(text).size(12.0), url);
                ui.vertical_centered(|ui| ui.add(link.open_in_new_tab(true)));
            }
        });
    });
}

/// A button for the main action.
fn primary(theme: &Theme, text: &str) -> Button<'static> {
    let ink = if theme.dark { theme.crust } else { Color32::WHITE };
    let text = RichText::new(text).font(medium(13.0)).color(ink);
    Button::new(text).fill(theme.accent()).min_size(vec2(72.0, 28.0))
}

fn dialog(ctx: &egui::Context, id: &str) -> egui::Modal {
    let frame = egui::Frame::window(&ctx.global_style()).inner_margin(20.0);
    egui::Modal::new(egui::Id::unique(id)).frame(frame).backdrop_color(Color32::from_black_alpha(110))
}

fn heading(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.add_space(2.0);
    ui.label(RichText::new(format!("  {text}")).font(medium(11.0)).color(theme.overlay));
}

/// A line of a menu of which one is chosen.
fn choice(ui: &mut Ui, on: bool, text: &str) -> egui::Response {
    ui.add(Button::selectable(on, text))
}

/// A few colours of a theme, at the right end of its line in the menu.
fn sample(ui: &Ui, theme: &Theme, row: egui::Rect) {
    let inks = [theme.accent(), theme.warning(), theme.ink(theme::Ink::series(7)), theme.ink(theme::Ink::series(0))];
    let size = vec2(12.0 * inks.len() as f32 + 6.0, 14.0);
    let card = egui::Rect::from_min_size(pos2(row.right() - size.x - 7.0, row.center().y - 7.0), size);
    let edge = egui::Stroke::new(1.0, theme.surface1);
    ui.painter().rect(card, 5.0, theme.base, edge, egui::StrokeKind::Inside);
    for (n, ink) in inks.into_iter().enumerate() {
        ui.painter().circle_filled(card.left_center() + vec2(9.0 + 12.0 * n as f32, 0.0), 3.5, ink);
    }
}

fn logo(ctx: &egui::Context) -> egui::TextureHandle {
    let icon = crate::icon();
    let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    ctx.load_texture("logo", image, egui::TextureOptions::LINEAR)
}

/// The name to suggest for a config of the current view.
fn config_name(doc: &Doc) -> String {
    let stem = || Path::new(&doc.file).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    if doc.config == Config::default() { stem() } else { doc.config.name.clone() }
}

#[cfg(target_arch = "wasm32")]
fn load(ctx: &egui::Context, path: &Path, part: Option<String>, how: Open) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let (ctx, path) = (ctx.clone(), path.to_owned());
    js_sys::futures::spawn_local(async move {
        let start = Instant::now();
        let doc = match crate::web::read(&path).await {
            Ok(bytes) => Doc::read(&path, part.as_deref(), bytes, &how, start),
            Err(text) => Err(Failure { text, unreadable: true }),
        };
        let _ = tx.send((None, doc));
        ctx.request_repaint();
    });
    rx
}

#[cfg(not(target_arch = "wasm32"))]
fn load(ctx: &egui::Context, path: &Path, part: Option<String>, how: Open) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let (ctx, path) = (ctx.clone(), path.to_owned());
    std::thread::spawn(move || {
        // From before reading, so that a change in the meantime is noticed.
        let stamp = crate::watch::stamp(&path);
        let _ = tx.send((stamp, Doc::open(&path, part.as_deref(), &how)));
        ctx.request_repaint();
    });
    rx
}

fn is_mac() -> bool {
    #[cfg(target_arch = "wasm32")]
    return crate::web::is_mac();
    #[cfg(not(target_arch = "wasm32"))]
    return cfg!(target_os = "macos");
}

fn shortcut(key: &str) -> String {
    if is_mac() { format!("⌘{key}") } else { format!("Ctrl+{key}") }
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
    let mut parts = vec![
        format!("{} rows", crate::axis::grouped(doc.table.rows as f64, 0)),
        format!("{} columns", doc.columns.len()),
    ];
    if let Some(f) = &doc.table.format {
        parts.push(match f.delimiter {
            b'\t' => "tab separated".into(),
            b' ' => "space separated".into(),
            c => format!("“{}” separated", c as char),
        });
        if f.decimal == b',' {
            parts.push("decimal comma".into());
        }
        if !f.header {
            parts.push("no header".into());
        }
        if f.encoding != "UTF-8" {
            parts.push(f.encoding.into());
        }
    } else {
        parts.push(doc.table.source.into());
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
        self.poll(&ctx);
        #[cfg(target_arch = "wasm32")]
        let files = crate::web::arrived(&ctx);
        #[cfg(not(target_arch = "wasm32"))]
        let files = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect::<Vec<_>>());
        for f in files {
            self.open(&ctx, f, None);
        }
        self.shortcuts(&ctx);

        let window = layout.tones(theme).window;
        let bar = egui::Frame::new().fill(window).inner_margin(egui::Margin::symmetric(8, 5));
        egui::Panel::top("top").frame(bar).show_separator_line(false).show(ui, |ui| {
            if self.copying.is_clean() {
                // A tooltip could reach into the picture.
                ui.visuals_mut().disabled_alpha = 1.0;
                ui.disable();
            }
            self.top_bar(ui, theme);
        });
        self.overlays(&ctx, theme);
        if self.tabs.is_empty() {
            let frame = egui::Frame::new().fill(window);
            egui::CentralPanel::default().frame(frame).show(ui, |ui| self.welcome(ui, theme));
        } else {
            let env = Env {
                theme,
                gpu: &self.gpu,
                fit_y: self.settings.fit_y,
                layout,
                clean: self.copying.is_clean(),
                doc_id: self.tabs[self.active].id,
            };
            let (mut again, mut close) = (false, false);
            let tab = &mut self.tabs[self.active];
            let mut column = self.settings.names_width.unwrap_or(names::COLUMN);
            let frame = egui::Frame::new().fill(window);
            let view = egui::CentralPanel::default().frame(frame).show(ui, |ui| match &mut tab.body {
                // Most files are there before a spinner would do more than flicker.
                Body::Loading(since, _) if since.elapsed().as_millis() < 150 => {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
                }
                Body::Loading(..) => {
                    ui.centered_and_justified(|ui| ui.add(egui::Spinner::new().size(28.0).color(theme.accent())));
                }
                Body::Failed(e) => (again, close) = failure(ui, theme, &tab.path, e),
                Body::Ready(doc) if doc.x.is_none() => names::choose_x(doc, ui, theme),
                Body::Ready(doc) => plots::show(doc, &mut tab.plots, ui, &env, &mut column),
            });
            self.copy_picture(&ctx, view.response.rect);
            if again {
                self.reload(&ctx);
            } else if close {
                self.close(self.active);
            }
            if column != self.settings.names_width.unwrap_or(names::COLUMN) {
                self.settings.names_width = Some(column);
            }
            if let Some(e) = self.gpu.lock().ok().and_then(|g| g.error.clone()) {
                self.toast = Some((format!("The plot renderer failed: {e}"), f64::INFINITY));
            }
        }
        let name = self.tabs.get(self.active).map_or("Graph Dracula".to_owned(), Tab::title);
        if self.window_title != name {
            #[cfg(target_arch = "wasm32")]
            crate::web::set_title(&name);
            #[cfg(not(target_arch = "wasm32"))]
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(name.clone()));
            self.window_title = name;
        }
        ctx.input(|i| {
            let v = i.viewport();
            if v.maximized != Some(true) && v.fullscreen != Some(true) {
                self.size = v.inner_rect.map(|r| [r.width().round(), r.height().round()]).or(self.size);
            }
        });
        // Not in every frame of a drag.
        if self.settings != self.saved && !ctx.input(|i| i.pointer.any_down()) {
            self.settings.save();
            self.saved = self.settings.clone();
        }
        #[cfg(feature = "script")]
        self.script.after_frame(&ctx, _frame);
    }

    fn on_exit(&mut self, _: Option<&glow::Context>) {
        self.settings.window = self.size.or(self.settings.window);
        self.settings.save();
    }

    #[cfg(feature = "script")]
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        let busy = self.tabs.iter().any(|t| matches!(t.body, Body::Loading(..)) || t.next.is_some());
        self.script.feed(ctx, raw, busy, &mut self.settings);
    }
}
