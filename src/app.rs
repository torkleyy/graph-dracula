//! The window: tabs, menus, file loading and messages.

use crate::{
    ask::{self, Ask},
    config::{self, Config, Place, Settings, SourceConfig},
    connect::{self, Connect},
    doc::{Doc, Open, Range},
    events,
    folder::{self, Folder, Limits},
    gpu::Gpu,
    limits,
    load::{End, Failure, Input},
    names,
    plots::{self, Env, PlotState},
    source::{self, Feed, Request},
    stream::{Address, State, Stream},
    theme::{self, Choice, Theme, medium, semibold},
    time::SEC,
    watch::{Stamp, Watch},
    zone::Zone,
};
use eframe::{
    egui::{self, Align, Align2, Button, Color32, FontId, Key, Layout, Modifiers, RichText, Sense, Ui, pos2, vec2},
    glow,
};
use std::{
    collections::{BTreeMap, btree_map::Entry},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc},
};
use web_time::Instant;

/// In a web page, which has no folders, and whose browser keeps some shortcuts for itself. It opens nothing but files, and
/// what belongs to live streams and sources returns at once, so that the compiler leaves it out.
const WEB: bool = cfg!(target_arch = "wasm32");
/// The size of the logo on the start page, in points.
const LOGO: usize = 88;
/// A window below this width is narrow, such as on a phone that is held upright.
const NARROW: f32 = 560.0;
/// Tabs are not wider than this, so that a long name leaves room for others.
const WIDEST: f32 = 280.0;
/// The radius of the corners where the open tab meets the edge of the bar.
const EAR: f32 = 7.0;

const MOUSE: [(&str, &str); 12] = [
    ("Scroll, pinch", "Zoom at the pointer"),
    ("Drag, sideways scroll", "Pan"),
    ("Right drag, Shift + left drag", "Zoom to a range of x"),
    ("⌘ + drag", "Zoom to a box"),
    ("Double-click", "Reset"),
    ("Any of these on an axis", "Only that axis"),
    ("Right-click an axis", "Exact limits, time zone"),
    ("Right-click a plot", "Hide it"),
    ("Drag the gap between plots", "Change their heights"),
    ("Click a name, its swatch", "Edit or hide the channel"),
    ("⌥ + click a swatch", "Show only that channel"),
    ("Drag a name", "Move it to another plot"),
];
/// Rows that arrived over a longer time than this do not go away without a question.
const PRECIOUS: i64 = 60 * SEC;
const TOUCH: [(&str, &str); 10] = [
    ("Tap", "Show the values there"),
    ("Drag the time label", "Move the cursor"),
    ("Swipe sideways", "Pan"),
    ("Swipe up or down", "Scroll the plots"),
    ("Pinch", "Zoom"),
    ("Pinch upright", "Zoom y"),
    ("Double-tap", "Reset"),
    ("Hold an axis", "Exact limits, time zone"),
    ("Hold a plot", "Hide it"),
    ("Tap a name", "Edit the channel"),
];
const KEYS: [(&str, &str); 12] = [
    ("O", "Open files"),
    ("⇧O", "Join files into one timeline"),
    ("L", "Open a live stream"),
    ("W", "Close the file"),
    ("R", "Reload the file and configs"),
    ("S", "Save the view as a config"),
    ("C", "Copy the view as an image"),
    ("E", "List the events"),
    ("Y", "Fit y to the visible range"),
    ("B", "Names beside the plots and back"),
    ("0", "Reset the zoom"),
    ("⇥", "Next file, with Shift the previous one"),
];

/// What becomes of files. One may have several tables, such as the sheets of a workbook.
struct Loaded {
    rx: mpsc::Receiver<(Stamp, Result<Vec<Doc>, Failure>)>,
    /// A page loads files only as long as somebody waits for them.
    #[cfg(target_arch = "wasm32")]
    _wanted: crate::worker::Wanted,
}

/// How much to load of a folder.
#[cfg_attr(target_arch = "wasm32", allow(dead_code))]
enum Amount {
    /// All of it if that is quick, or always if the memory has room and it was like that before.
    Fitting { again: bool },
    /// The user wants all of it.
    All,
    /// What is loaded of a large one, and what is in view.
    Part(Box<Folder>, Option<folder::Span>),
}

/// The lines that were added to a file, if nothing else has changed.
type Tail = mpsc::Receiver<(Stamp, Option<(Vec<u8>, End)>)>;

enum Body {
    Loading(Instant, Loaded),
    /// For the first rows of a stream.
    Waiting,
    Failed(String),
    Ready(Box<Doc>),
}

struct Tab {
    id: u64,
    /// A file or folder.
    path: PathBuf,
    /// The table in the file that this shows, once it is known.
    part: Option<String>,
    /// The file has others, too.
    several: bool,
    /// The files that are one timeline here, which begin with `path`; empty if the file is on its own.
    joined: Vec<Input>,
    body: Body,
    plots: PlotState,
    /// The config from the command line.
    config: Option<PathBuf>,
    /// What to load from a server instead of files.
    source: Option<Request>,
    /// What sends the rows while they are shown.
    stream: Option<Stream>,
    /// The view, and since when it has been at rest.
    rest: (Range, f64),
    /// The file as it was when it was read.
    stamp: Stamp,
    /// The user wants all of a folder, however large it is.
    whole: bool,
    /// Reading the changed file has failed, which was reported.
    failing: bool,
    /// The changed file while it is read, and the revision of the document at that time.
    next: Option<(u64, Loaded)>,
    /// Or only its new lines while they are read.
    tail: Option<Tail>,
}

impl Tab {
    fn new(id: u64, path: PathBuf, config: Option<PathBuf>, body: Body) -> Self {
        Self {
            id,
            path,
            part: None,
            several: false,
            joined: Vec::new(),
            body,
            plots: PlotState::default(),
            config,
            source: None,
            stream: None,
            rest: ((0.0, 0.0), 0.0),
            stamp: None,
            whole: false,
            failing: false,
            next: None,
            tail: None,
        }
    }

    /// Whether the rows are from files.
    fn has_files(&self) -> bool {
        self.source.is_none() && self.stream.is_none()
    }

    fn inputs(&self) -> Vec<Input> {
        if self.joined.is_empty() {
            vec![Input { path: self.path.clone(), parts: self.part.iter().cloned().collect() }]
        } else {
            self.joined.clone()
        }
    }

    fn files(&self) -> Vec<PathBuf> {
        if !self.has_files() { Vec::new() } else { self.inputs().into_iter().map(|i| i.path).collect() }
    }

    /// Whether this shows a table of the file, and nothing else.
    fn is_from(&self, path: &Path) -> bool {
        self.joined.is_empty() && self.has_files() && self.path == path
    }

    /// Reads the files again. What a server has sent is asked for again only if it has to be `fresh`.
    fn load(&self, ctx: &egui::Context, how: Open, fresh: bool) -> Loaded {
        let Some(request) = self.source.clone() else {
            let doc = self.doc().filter(|_| !fresh);
            let part = doc.and_then(|d| Some(Amount::Part(d.folder.clone()?, d.moments(d.view))));
            let fitting = if self.whole { Amount::All } else { Amount::Fitting { again: doc.is_some() } };
            return load(ctx, self.inputs(), !self.joined.is_empty(), how, part.unwrap_or(fitting));
        };
        let feed = self.doc().and_then(|d| d.feed.clone()).filter(|_| !fresh);
        in_background(ctx, None, move || match feed {
            Some(feed) => feed.read(&how).map(|d| vec![d]),
            None => Feed::open(&request, &how).map(|d| vec![d]),
        })
    }

    /// The name of its sheet, if the file has several.
    fn sheet(&self) -> Option<&str> {
        self.part.as_ref().filter(|_| self.several).and_then(|p| p.rsplit('/').next())
    }

    fn title(&self) -> String {
        if let Some(s) = &self.source {
            return s.title();
        } else if let Some(s) = &self.stream {
            return s.name.clone();
        }
        let file = title(&self.path);
        match (self.joined.len(), self.sheet()) {
            (0, Some(sheet)) => format!("{file} · {sheet}"),
            (0 | 1, _) => file,
            (n, _) => format!("{file} + {}", n - 1),
        }
    }

    fn doc(&self) -> Option<&Doc> {
        if let Body::Ready(doc) = &self.body { Some(doc) } else { None }
    }

    /// Lays out all rows of the stream anew.
    fn read_stream(&mut self, how: &Open) {
        if WEB {
            return;
        }
        let Some(stream) = &mut self.stream else { return };
        stream.lines.start_over();
        self.body = match Doc::stream(&mut stream.lines, &self.path, how, None) {
            Ok(Some(doc)) => Body::Ready(Box::new(doc)),
            Ok(None) => Body::Waiting,
            Err(e) => Body::Failed(e),
        };
        self.plots = PlotState::default();
    }

    fn first_open(&self) -> Open {
        self.config.clone().map_or(Open::Matching, Open::Config)
    }
}

/// What the menu of a tab asks for.
enum Act {
    Close(usize),
    CloseOthers(usize),
    /// Makes one tab out of those with these numbers.
    Join(Vec<u64>),
    /// Opens the joined files on their own.
    Split(usize),
}

/// What would lose rows that were not saved.
#[derive(Clone, Copy, PartialEq)]
enum Leaving {
    /// The tab with this number.
    Tab(u64),
    App,
}

/// Files that were opened at once, and may belong together.
struct Offer {
    tabs: Vec<u64>,
    until: Option<f64>,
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
    /// The number of the tab that the bar has scrolled to, and the room for tabs at that time.
    in_sight: (u64, f32),
    next_id: u64,
    settings: Settings,
    saved: Settings,
    /// The theme, whether it is for touch, and whether there are tabs.
    applied: Option<(*const Theme, bool, bool)>,
    /// The last input came from a finger.
    touch: bool,
    /// There is little room from left to right, see `NARROW`.
    narrow: bool,
    gpu: Arc<Mutex<Gpu>>,
    save_as: Option<String>,
    show_controls: bool,
    toast: Option<(String, f64)>,
    offer: Option<Offer>,
    /// The configs that load from a server.
    sources: Vec<Config>,
    ask: Option<Ask>,
    connect: Option<Connect>,
    leaving: Option<Leaving>,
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
    pub fn new(
        cc: &eframe::CreationContext,
        files: Vec<PathBuf>,
        streams: Vec<Address>,
        config: Option<PathBuf>,
        join: bool,
    ) -> Self {
        cc.egui_ctx.set_fonts(theme::fonts());
        #[cfg(not(target_arch = "wasm32"))]
        cc.egui_ctx.add_font_provider(Arc::<theme::SystemFonts>::default());
        // Zooming the interface would fight with zooming the plots.
        cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
        let settings = Settings::load();
        if let Some(l) = &settings.language {
            config::set_language(l);
        }
        let mut app = Self {
            tabs: Vec::new(),
            active: 0,
            in_sight: (0, 0.0),
            next_id: 1,
            saved: settings.clone(),
            settings,
            applied: None,
            touch: starts_with_touch(),
            narrow: false,
            gpu: Arc::default(),
            save_as: None,
            show_controls: false,
            toast: None,
            offer: None,
            sources: Vec::new(),
            ask: None,
            connect: None,
            leaving: None,
            watch: Watch::new(&cc.egui_ctx),
            copying: Copying::No,
            picture: Arc::default(),
            logo: logo(&cc.egui_ctx),
            window_title: String::new(),
            size: None,
            #[cfg(feature = "script")]
            script: crate::script::Script::from_env(),
        };
        app.find_sources();
        for address in &streams {
            app.open_stream(&cc.egui_ctx, address.clone(), None, config.clone());
        }
        if files.is_empty()
            && let Some(path) = config.clone().filter(|_| streams.is_empty())
        {
            match Config::load(&path) {
                Ok(c) if c.source.is_some() => app.open_source(&cc.egui_ctx, &c, false),
                Ok(c) => app.toast = Some((format!("{} has no [source] to load from", c.name), 6.0)),
                Err(e) => app.toast = Some((e, 6.0)),
            }
        } else if join {
            app.open_joined(&cc.egui_ctx, files.into_iter().map(Input::from), config);
        } else {
            app.open_all(&cc.egui_ctx, files, config);
        }
        app
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf, config: Option<PathBuf>) {
        let path = std::path::absolute(&path).unwrap_or(path);
        self.open_tab(ctx, vec![path.into()], false, config);
    }

    /// Opens each file in its own tab.
    fn open_all(&mut self, ctx: &egui::Context, files: Vec<PathBuf>, config: Option<PathBuf>) {
        let files = files.into_iter().map(|f| std::path::absolute(&f).unwrap_or(f).into());
        let tabs: Vec<u64> = files.map(|f| self.open_tab(ctx, vec![f], false, config.clone())).collect();
        if tabs.len() > 1 {
            self.offer = Some(Offer { tabs, until: None });
        }
    }

    /// Opens the files as one timeline.
    fn open_joined(&mut self, ctx: &egui::Context, inputs: impl IntoIterator<Item = Input>, config: Option<PathBuf>) {
        let mut files: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        for i in inputs {
            let path = std::path::absolute(&i.path).unwrap_or(i.path);
            match files.entry(path) {
                Entry::Vacant(e) => _ = e.insert(i.parts),
                // All tables of a file include the wanted ones.
                Entry::Occupied(mut e) if e.get().is_empty() || i.parts.is_empty() => e.get_mut().clear(),
                Entry::Occupied(mut e) => e.get_mut().extend(i.parts),
            }
        }
        let inputs: Vec<Input> = files.into_iter().map(|(path, parts)| Input { path, parts }).collect();
        match &inputs[..] {
            [] => {}
            // A file with one table needs no joining.
            [one] if self.tabs.iter().any(|t| t.is_from(&one.path) && !t.several && t.doc().is_some()) => {
                self.open(ctx, one.path.clone(), config);
            }
            _ => _ = self.open_tab(ctx, inputs, true, config),
        }
    }

    /// Opens a tab with a file, or with joined ones. Returns its number.
    fn open_tab(&mut self, ctx: &egui::Context, inputs: Vec<Input>, join: bool, config: Option<PathBuf>) -> u64 {
        let path = inputs[0].path.clone();
        let same = |t: &Tab| if join { t.joined == inputs } else { t.is_from(&path) };
        if let Some(i) = self.tabs.iter().position(same) {
            self.active = i;
            // Sheets that were closed come back.
            if !self.tabs[i].several {
                return self.tabs[i].id;
            }
        }
        let how = config.clone().map_or(Open::Matching, Open::Config);
        let body =
            Body::Loading(Instant::now(), load(ctx, inputs.clone(), join, how, Amount::Fitting { again: false }));
        let id = self.next_id;
        let joined = if join { inputs } else { Vec::new() };
        self.tabs.push(Tab { joined, ..Tab::new(id, path, config, body) });
        self.next_id += 1;
        self.active = self.tabs.len() - 1;
        id
    }

    fn find_sources(&mut self) {
        if !WEB {
            self.sources = config::available(None).0.into_iter().filter(|c| c.source.is_some()).collect();
        }
    }

    /// Loads from a server, after a dialog if there is something to choose.
    fn open_source(&mut self, ctx: &egui::Context, config: &Config, again: bool) {
        if WEB {
            return;
        }
        if let Some(Ok(address)) = config.source.as_ref().and_then(source::stream) {
            return self.open_stream(ctx, address, Some(config.name.clone()), config.path.clone());
        }
        self.ask = Ask::new(config, self.settings.sources.get(&config.name), again);
        if let Some(request) = self.ask.as_ref().and_then(Ask::settled) {
            self.ask = None;
            self.open_request(ctx, request);
        }
    }

    fn open_request(&mut self, ctx: &egui::Context, request: Request) {
        if let Some(i) = self.tabs.iter().position(|t| t.source.as_ref() == Some(&request)) {
            self.active = i;
            return;
        }
        self.settings.sources.insert(request.name.clone(), request.values.clone());
        let tab = Tab::new(self.next_id, request.path(), Some(request.config.clone()), Body::Failed(String::new()));
        let tab = Tab { source: Some(request), ..tab };
        let body = Body::Loading(Instant::now(), tab.load(ctx, tab.first_open(), true));
        self.next_id += 1;
        self.tabs.push(Tab { body, ..tab });
        self.active = self.tabs.len() - 1;
    }

    /// Opens a live stream, which has the name of its config, if any.
    fn open_stream(&mut self, ctx: &egui::Context, address: Address, name: Option<String>, config: Option<PathBuf>) {
        if WEB {
            return;
        }
        if let Some(i) = self.tabs.iter().position(|t| t.stream.as_ref().is_some_and(|s| s.address == address)) {
            self.active = i;
            return;
        }
        if name.is_none() && address != Address::Input {
            self.settings.remember_stream(&address.to_string());
        }
        let name = name.unwrap_or_else(|| address.title());
        let path = config::dir().join(name.replace(['/', '\\', ':'], "_"));
        let stream = Some(Stream::open(address, name, ctx));
        self.tabs.push(Tab { stream, ..Tab::new(self.next_id, path, config, Body::Waiting) });
        self.next_id += 1;
        self.active = self.tabs.len() - 1;
    }

    /// Shows the rows that have arrived since.
    fn receive(&mut self, ctx: &egui::Context) {
        if WEB {
            return;
        }
        let held = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let how = tab.first_open();
            let Some(stream) = &mut tab.stream else { continue };
            let on = i == self.active;
            if on && held {
                // The plots must not move away under a pointer that drags something.
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                continue;
            }
            if !stream.receive() {
                continue;
            }
            let start = Instant::now();
            if let Body::Ready(doc) = &mut tab.body
                && let Some(more) = stream.lines.more(&doc.table)
            {
                tab.plots.land(doc);
                if !doc.grow(more) || doc.looks_different() {
                    stream.lines.start_over();
                }
            }
            let whole = stream.lines.is_stale();
            if stream.lines.is_stale() {
                // The channels must not change under an open editor or a dragged name.
                stream.behind = !tab.plots.names.is_idle();
                if let Body::Ready(doc) = &mut tab.body {
                    tab.plots.land(doc);
                }
                let old = if let Body::Ready(doc) = &tab.body { Some(&**doc) } else { None };
                let new = if stream.behind { Ok(None) } else { Doc::stream(&mut stream.lines, &tab.path, &how, old) };
                match new {
                    Ok(Some(new)) => {
                        tab.plots.focus = None;
                        tab.body = Body::Ready(Box::new(new));
                    }
                    Ok(None) => {}
                    Err(e) => tab.body = Body::Failed(e),
                }
            }
            // If all has to be read each time, that should not happen as often.
            stream.shown(start.elapsed() * if whole { 3 } else { 1 }, on);
        }
    }

    /// Asks the server for more once the view rests beyond what is there, or loads more files of a large folder.
    fn load_more(&mut self, ctx: &egui::Context) {
        if WEB {
            return;
        }
        let Some(tab) = self.tabs.get_mut(self.active).filter(|t| t.next.is_none()) else { return };
        let Body::Ready(doc) = &mut tab.body else { return };
        let (now, held) = ctx.input(|i| (i.time, i.pointer.any_down()));
        let moved = tab.rest.0 != doc.view;
        if moved || held {
            tab.rest = (doc.view, now);
        }
        if moved && let Some(feed) = &mut doc.feed {
            // Whoever moves on wants to see more, even after a failure or where nothing was so far.
            feed.go_on();
            tab.failing = false;
        }
        if moved && doc.folder.is_some() {
            tab.failing = false;
        }
        let view = doc.moments(doc.view);
        let more = doc.lacks_files();
        let part = doc.feed.as_ref().zip(view).and_then(|(f, view)| f.missing(view, source::now()));
        if tab.failing || part.is_none() && !more {
            return;
        }
        if now - tab.rest.1 < 0.3 {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
            return;
        }
        let how = Open::Again(Box::new(doc.arrangement()));
        let more = if let Some((mut feed, part)) = doc.feed.clone().zip(part) {
            in_background(ctx, None, move || {
                feed.load(part, source::now()).map_err(|text| Failure { text, unreadable: true })?;
                feed.read(&how).map(|d| vec![d])
            })
        } else if let Some(folder) = doc.folder.clone() {
            in_background(ctx, tab.stamp, move || folder.go_on(view, &how, false, Limits::here()))
        } else {
            return;
        };
        tab.next = Some((doc.revision, more));
    }

    /// Loads the other files of a large folder as well, while the ones there are stay in use.
    fn load_whole(&mut self, ctx: &egui::Context) {
        let tab = &mut self.tabs[self.active];
        tab.whole = true;
        if let Body::Ready(doc) = &tab.body {
            let how = Open::Again(Box::new(doc.arrangement()));
            tab.next = Some((doc.revision, tab.load(ctx, how, true)));
        }
    }

    fn act(&mut self, ctx: &egui::Context, act: Act) {
        match act {
            Act::Close(i) => self.leave(i),
            Act::CloseOthers(i) => {
                let id = self.tabs[i].id;
                (0..self.tabs.len()).rev().for_each(|k| {
                    if self.tabs[k].id != id {
                        self.leave(k);
                    }
                });
            }
            Act::Join(ids) => {
                let chosen = |t: &Tab| ids.contains(&t.id);
                let files: Vec<Input> = self.tabs.iter().filter(|t| chosen(t)).flat_map(Tab::inputs).collect();
                let at = self.tabs.iter().position(chosen).unwrap_or(0);
                // The others close after this one, so that a web page keeps their files.
                self.open_joined(ctx, files, None);
                let new = self.tabs[self.active].id;
                for k in (0..self.tabs.len()).rev().filter(|k| *k != self.active).collect::<Vec<_>>() {
                    if ids.contains(&self.tabs[k].id) && self.tabs[k].id != new {
                        self.close(k);
                    }
                }
                let from = self.tabs.iter().position(|t| t.id == new).unwrap_or(0);
                let tab = self.tabs.remove(from);
                self.active = at.min(self.tabs.len());
                self.tabs.insert(self.active, tab);
            }
            Act::Split(i) => {
                let (id, files) = (self.tabs[i].id, self.tabs[i].files());
                files.into_iter().for_each(|f| self.open(ctx, f, None));
                if let Some(i) = self.tabs.iter().position(|t| t.id == id) {
                    self.close(i);
                }
            }
        }
    }

    /// The tabs with the same columns as this one, if there are several.
    fn alike(&self, i: usize) -> Vec<u64> {
        let Some(doc) = self.tabs[i].doc() else { return Vec::new() };
        if !self.tabs[i].has_files() {
            return Vec::new();
        }
        let alike = self.tabs.iter().filter(|t| t.has_files() && t.doc().is_some_and(|d| d.joins_with(doc)));
        let alike: Vec<u64> = alike.map(|t| t.id).collect();
        if alike.len() > 1 { alike } else { Vec::new() }
    }

    /// Says how many files or sheets these tabs are.
    fn count(&self, ids: &[u64]) -> String {
        let of = || self.tabs.iter().filter(|t| ids.contains(&t.id));
        let sheets = of().any(|a| of().any(|b| a.id != b.id && a.path == b.path));
        format!("{} {}", ids.len(), if sheets { "tables" } else { "files" })
    }

    /// Asks once whether files that were opened together should be joined.
    fn offer(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(offer) = &mut self.offer else { return };
        let tabs: Vec<&Tab> = self.tabs.iter().filter(|t| offer.tabs.contains(&t.id)).collect();
        if tabs.iter().any(|t| matches!(t.body, Body::Loading(..))) {
            return;
        }
        let first = tabs.iter().find_map(|t| t.doc());
        let same = |t: &&&Tab| t.doc().zip(first).is_some_and(|(a, b)| a.joins_with(b));
        let same: Vec<u64> = tabs.iter().filter(same).map(|t| t.id).collect();
        let now = ctx.input(|i| i.time);
        let until = *offer.until.get_or_insert(now + 12.0);
        if same.len() < 2 || now > until {
            self.offer = None;
            return;
        }
        let (mut join, mut close) = (false, false);
        let area = egui::Area::new(egui::Id::unique("offer")).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -56.0));
        area.show(ctx, |ui| {
            ui.set_max_width(ctx.content_rect().width() - 32.0);
            egui::Frame::popup(ui.style()).inner_margin(egui::Margin::symmetric(14, 8)).show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.colored_label(theme.text, format!("{} have the same columns.", self.count(&same)));
                    join = ui.link("Join them into one timeline").clicked();
                    close = ui.button(RichText::new("×").color(theme.overlay)).clicked();
                });
            });
        });
        ctx.request_repaint_after_secs((until - now) as f32 + 0.01);
        if join || close {
            self.offer = None;
        }
        if join {
            self.act(ctx, Act::Join(same));
        }
    }

    /// Shows the tables of a file in place of the tab that waited for them. Returns how many tabs these are.
    fn arrive(&mut self, i: usize, stamp: Stamp, mut docs: Vec<Doc>) -> usize {
        let old = self.tabs.remove(i);
        if old.joined.len() < 2 && old.source.is_none() {
            self.settings.remember(&old.path);
        }
        docs.retain(|d| !old.joined.is_empty() || !self.tabs.iter().any(|t| t.is_from(&old.path) && t.part == d.part));
        let (count, first) = (docs.len(), self.next_id);
        for (k, doc) in docs.into_iter().enumerate() {
            let id = if k == 0 { old.id } else { self.next_id };
            self.next_id += (k > 0) as u64;
            let (part, several) = (doc.part.clone(), doc.several || old.several);
            let tab = Tab::new(id, old.path.clone(), old.config.clone(), Body::Ready(Box::new(doc)));
            let (joined, source, whole) = (old.joined.clone(), old.source.clone(), old.whole);
            self.tabs.insert(i + k, Tab { part, several, stamp, joined, source, whole, ..tab });
        }
        if count > 1 {
            // The sheets may belong together as well.
            let mut tabs = self.offer.take().map_or(Vec::new(), |o| o.tabs);
            if !tabs.contains(&old.id) {
                tabs = vec![old.id];
            }
            tabs.extend(first..self.next_id);
            self.offer = Some(Offer { tabs, until: None });
        }
        if self.active > i {
            self.active = self.active + count - 1;
        } else if self.active == i && count == 0 {
            self.active = self.tabs.iter().position(|t| t.is_from(&old.path)).unwrap_or(0);
        }
        count
    }

    #[cfg(target_arch = "wasm32")]
    fn open_dialog(&mut self, ctx: &egui::Context, join: bool) {
        crate::web::pick(ctx, join);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn open_dialog(&mut self, ctx: &egui::Context, join: bool) {
        let dialog =
            rfd::FileDialog::new().add_filter("Tables", &crate::formats::ENDINGS).add_filter("All files", &["*"]);
        if join {
            let files = dialog.set_title("Join files into one timeline").pick_files();
            self.open_joined(ctx, files.unwrap_or_default().into_iter().map(Input::from), None);
        } else {
            self.open_all(ctx, dialog.pick_files().unwrap_or_default(), None);
        }
    }

    /// Closes a tab, after a question if that would lose something.
    fn leave(&mut self, i: usize) {
        if self.tabs[i].stream.as_ref().is_some_and(|s| s.lines.unsaved() > PRECIOUS) {
            (self.active, self.leaving) = (i, Some(Leaving::Tab(self.tabs[i].id)));
        } else {
            self.close(i);
        }
    }

    /// Lets the user save the rows of a stream as a file. Returns whether that is done.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_rows(&mut self, ctx: &egui::Context, i: usize) -> bool {
        let tab = &mut self.tabs[i];
        let (Some(stream), Body::Ready(doc)) = (&mut tab.stream, &tab.body) else { return false };
        let t = crate::time::fields(Zone::Local.local(source::now()));
        let name = stream.name.replace(['/', '\\', ':'], "_");
        let name = format!("{name} {}-{:02}-{:02} {:02}-{:02}.csv", t.year, t.month, t.day, t.hour, t.min);
        let dialog = rfd::FileDialog::new().add_filter("CSV", &["csv"]).set_file_name(name);
        let Some(path) = dialog.save_file() else { return false };
        // Looking up the offset for every row would take most of the time. It changes at a full quarter of an hour.
        let mut known = (i64::MIN, 0);
        let offset = |ns: i64| {
            let quarter = ns.div_euclid(900 * SEC);
            if known.0 != quarter {
                known = (quarter, Zone::Local.offset(ns));
            }
            known.1
        };
        let file = std::fs::File::create(&path);
        let saved = file.and_then(|f| stream.lines.save(&doc.table, &mut std::io::BufWriter::new(f), offset));
        let text = match &saved {
            Ok(()) => format!("Saved {}", path.display()),
            Err(e) => format!("Could not save {}: {e}", path.display()),
        };
        self.toast = Some((text, ctx.input(|i| i.time) + 4.0));
        saved.is_ok()
    }

    #[cfg(target_arch = "wasm32")]
    fn save_rows(&mut self, _: &egui::Context, _: usize) -> bool {
        false
    }

    /// Asks what to do with rows that would be lost.
    fn leaving_dialog(&mut self, ctx: &egui::Context, theme: &Theme) {
        let precious = |t: &Tab| t.stream.as_ref().is_some_and(|s| s.lines.unsaved() > PRECIOUS);
        // Nobody is there to answer a scripted run.
        let asks = !cfg!(feature = "script") && self.tabs.iter().any(precious);
        crate::quit::ask_first(asks);
        if asks && ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.leaving = Some(Leaving::App);
        }
        let Some(leaving) = self.leaving else { return };
        let of = |t: &Tab| precious(t) && (leaving == Leaving::App || leaving == Leaving::Tab(t.id));
        let Some(i) = self.tabs.iter().position(of) else {
            // All are saved.
            self.leaving = None;
            match leaving {
                Leaving::App => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Leaving::Tab(id) => _ = self.tabs.iter().position(|t| t.id == id).map(|i| self.close(i)),
            }
            return;
        };
        let (name, rows) = (self.tabs[i].title(), self.tabs[i].doc().map_or(0, |d| d.table.rows));
        let (mut save, mut discard, mut cancel) = (false, false, false);
        let modal = dialog(ctx, "leaving").show(ctx, |ui| {
            ui.set_width(380.0);
            let head = format!("Save the rows of {name}?");
            ui.label(RichText::new(head).font(semibold(16.0)).color(theme.text));
            ui.add_space(2.0);
            ui.label(format!("{} rows have arrived and are in no file yet.", crate::axis::grouped(rows as f64, 0)));
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                save = ui.add(primary(theme, "Save …")).clicked();
                discard = ui.add(Button::new("Discard").min_size(vec2(72.0, 28.0))).clicked();
                cancel = ui.add(Button::new("Cancel").min_size(vec2(72.0, 28.0))).clicked();
            });
        });
        if save {
            self.save_rows(ctx, i);
        } else if discard {
            self.close(i);
        } else if cancel || modal.should_close() {
            self.leaving = None;
        }
    }

    fn close(&mut self, i: usize) {
        let _tab = self.tabs.remove(i);
        #[cfg(target_arch = "wasm32")]
        for file in _tab.files().iter().filter(|f| !self.tabs.iter().any(|t| t.files().contains(f))) {
            crate::web::forget(file);
        }
        if self.active > i || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        let mut next = 0;
        while let Some(tab) = self.tabs.get_mut(next) {
            next += 1;
            let Body::Loading(_, loaded) = &tab.body else { continue };
            tab.body = match loaded.rx.try_recv() {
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
        self.receive(ctx);
    }

    /// Reads files again that were written since, and keeps the view.
    fn follow_changes(&mut self, ctx: &egui::Context) {
        let changed = self.watch.changed();
        let mut arrived = Vec::new();
        for (i, tab) in self.tabs.iter_mut().enumerate() {
            let how = tab.first_open();
            if matches!(tab.body, Body::Loading(..)) || tab.stream.is_some() {
                continue;
            }
            // The channels must not change under an open editor or a dragged name.
            let busy = ctx.input(|i| i.pointer.any_down() || i.pointer.any_released());
            if !tab.plots.names.is_idle() || busy {
                continue;
            }
            let revision = if let Body::Ready(doc) = &tab.body { doc.revision } else { 0 };
            let mut whole = false;
            if let Some(rx) = &tab.tail {
                let found = match rx.try_recv() {
                    Err(mpsc::TryRecvError::Empty) => continue,
                    found => found.ok(),
                };
                tab.tail = None;
                if let (Some((stamp, Some((lines, end)))), Body::Ready(doc)) = (found, &mut tab.body) {
                    tab.plots.land(doc);
                    whole = !doc.append(&lines, end);
                    tab.stamp = if whole { tab.stamp } else { stamp };
                } else {
                    whole = true;
                }
            }
            let Some((started, loaded)) = &tab.next else {
                let new = !whole && changed.contains(&tab.files());
                if new
                    && let Body::Ready(doc) = &tab.body
                    && let Some(end) = &doc.end
                {
                    tab.tail = Some(read_tail(ctx, tab.path.clone(), end.clone()));
                } else if new || whole {
                    let how = if let Body::Ready(d) = &tab.body { Open::Again(Box::new(d.arrangement())) } else { how };
                    tab.next = Some((revision, tab.load(ctx, how, false)));
                }
                continue;
            };
            let result = match loaded.rx.try_recv() {
                Err(mpsc::TryRecvError::Empty) => continue,
                Ok((stamp, Ok(docs))) if *started != revision && tab.whole && tab.doc().is_some_and(is_part) => {
                    // Loading all of a folder may take long, so only what has changed meanwhile is done again.
                    let Some(now) = tab.doc().map(Doc::arrangement) else { continue };
                    let again = move || Ok(docs.into_iter().map(|d| d.arranged(&now)).collect());
                    tab.next = Some((revision, in_background(ctx, stamp, again)));
                    continue;
                }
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
                    let feeds = new.feed.as_ref().zip(doc.feed.as_ref());
                    let told = feeds.and_then(|(new, old)| new.gave_up(old));
                    **doc = new;
                    tab.failing = false;
                    if let Some(text) = told {
                        self.toast = Some((text, ctx.input(|i| i.time) + 6.0));
                    }
                }
                (Ok(new), _) => arrived.push((i, stamp, new)),
                (Err(e), Body::Ready(_)) => {
                    if !std::mem::replace(&mut tab.failing, true) {
                        let parts = tab.source.is_some() || tab.doc().is_some_and(|d| d.folder.is_some());
                        let what = if parts { "load more of" } else { "reload" };
                        let text = format!("Could not {what} {}: {}", tab.title(), e.text);
                        self.toast = Some((text, ctx.input(|i| i.time) + 4.0));
                    }
                }
                (Err(e), body) => *body = Body::Failed(e.text),
            }
        }
        for (i, stamp, docs) in arrived.into_iter().rev() {
            self.arrive(i, stamp, docs);
        }
        self.load_more(ctx);
        let idle =
            |t: &&Tab| t.has_files() && t.next.is_none() && t.tail.is_none() && !matches!(t.body, Body::Loading(..));
        self.watch.set(self.tabs.iter().filter(idle).map(|t| (t.files(), t.stamp)).collect());
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        let asking = self.ask.is_some() || self.connect.is_some() || self.leaving.is_some();
        if self.save_as.is_some() || self.show_controls || asking {
            return;
        }
        let press = |k| ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, k));
        if !WEB && ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::O)) {
            self.open_dialog(ctx, true);
        } else if !WEB && press(Key::L) {
            self.connect = Some(Connect::new(ctx, &self.settings.streams));
        } else if press(Key::O) {
            self.open_dialog(ctx, false);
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
            self.leave(self.active);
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
            } else if press(Key::B) {
                self.settings.toggle_names(self.narrow);
            } else if !WEB && events::possible(doc) && press(Key::E) {
                self.settings.events ^= true;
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
        if tab.stream.is_some() {
            return tab.read_stream(&how);
        }
        tab.body = Body::Loading(Instant::now(), tab.load(ctx, how, true));
        (tab.plots, tab.next, tab.tail, tab.failing) = (PlotState::default(), None, None, false);
    }

    /// What the button in the bar opens. In the browser, there is nothing to choose.
    fn open_menu(&mut self, ui: &mut Ui, theme: &Theme) {
        let ctx = ui.ctx().clone();
        if WEB {
            if ui.button("Open").on_hover_text(shortcut("O")).clicked() {
                self.open_dialog(&ctx, false);
            }
            return;
        }
        let mut chosen = None;
        theme::menu(ui, "Open", |ui| {
            ui.set_min_width(210.0);
            if ui.add(Button::new("Files …").shortcut_text(shortcut("O"))).clicked() {
                self.open_dialog(&ctx, false);
            }
            if ui.add(Button::new("Live stream …").shortcut_text(shortcut("L"))).clicked() {
                self.connect = Some(Connect::new(&ctx, &self.settings.streams));
            }
            if self.sources.is_empty() {
                return;
            }
            ui.separator();
            heading(ui, theme, "Sources");
            for c in &self.sources {
                if ui.button(&c.name).clicked() {
                    chosen = Some(c.clone());
                }
            }
        });
        if let Some(c) = chosen {
            self.open_source(&ctx, &c, false);
        }
    }

    /// Without tabs, nothing has to stand out from the bar.
    fn bar(&self, theme: &Theme) -> Color32 {
        if self.tabs.is_empty() { theme.window() } else { theme.bar() }
    }

    fn top_bar(&mut self, ui: &mut Ui, theme: &Theme) {
        let ctx = ui.ctx().clone();
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            self.open_menu(ui, theme);
            if let Some(Tab { body: Body::Ready(doc), plots, .. }) = self.tabs.get_mut(self.active)
                && doc.x.is_some()
            {
                let folded = self.settings.folds_names(self.narrow);
                let what = match self.settings.names_inside {
                    _ if folded => "Names beside the plots",
                    true => "Names in the plots",
                    false => "Names above the plots",
                };
                let hint = format!("{what} ({})", shortcut("B"));
                if fold_button(ui, theme, folded).on_hover_text(hint).clicked() {
                    self.settings.toggle_names(self.narrow);
                }
                if folded {
                    names::menu(doc, plots, ui, theme, "Channels", true);
                }
            }
            if !self.tabs.is_empty() && !self.narrow {
                let (line, _) = ui.allocate_exact_size(vec2(13.0, 16.0), egui::Sense::hover());
                ui.painter().vline(line.center().x, line.y_range(), egui::Stroke::new(1.0, theme.surface1));
            }
            let mut act = None;
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.menus(ui, theme);
                self.live_menu(ui, theme);
                let mut whole = false;
                if let Some(Tab { body: Body::Ready(doc), source, next, .. }) = self.tabs.get(self.active) {
                    let loading = (source.is_some() || doc.folder.is_some()) && next.is_some();
                    if let Some(folder) = &doc.folder {
                        whole = folder_menu(folder, loading, ui);
                    }
                    if self.narrow {
                        remarks(doc, ui, theme);
                    } else {
                        status(doc, loading, ui, theme);
                    }
                }
                if whole {
                    self.load_whole(&ctx);
                }
                ui.add_space(8.0);
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    // The button to close the tab has to stay in sight.
                    let width = ui.available_width();
                    let room = WIDEST.min(width - 2.0 * EAR);
                    egui::ScrollArea::horizontal()
                        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                        .show(ui, |ui| {
                            ui.add_space(EAR);
                            for (i, tab) in self.tabs.iter().enumerate() {
                                let on = i == self.active;
                                // The name of the file is on the first of its sheets.
                                let beside = i > 0 && self.tabs[i - 1].is_from(&tab.path) && tab.joined.is_empty();
                                let sheet = tab.sheet().filter(|_| beside).map(str::to_owned);
                                let name = sheet.unwrap_or_else(|| tab.title());
                                let (r, close) = tab_button(ui, theme, tab.id, name, on, room);
                                if on && self.in_sight != (tab.id, width) {
                                    self.in_sight = (tab.id, width);
                                    ui.scroll_to_rect(r.rect.expand(EAR), None);
                                }
                                egui::Popup::context_menu(&r).show(|ui| act = act.take().or(self.tab_menu(ui, i)));
                                let mut paths: Vec<_> = tab.files().iter().map(|f| f.display().to_string()).collect();
                                if paths.len() > 20 {
                                    paths.splice(20.., [format!("and {} more", tab.joined.len() - 20)]);
                                }
                                // The path does not tell all of a name that was cut.
                                if paths.is_empty() || tab.sheet().is_some() {
                                    paths.insert(0, tab.title());
                                }
                                let r = r.on_hover_text(paths.join("\n"));
                                if r.clicked() {
                                    self.active = i;
                                }
                                if r.middle_clicked() || close {
                                    act = Some(Act::Close(i));
                                }
                            }
                            ui.add_space(EAR);
                        });
                });
            });
            if let Some(act) = act {
                self.act(&ctx, act);
            }
        });
    }

    /// What a stream does, and what to do with it. Laid out from the right.
    fn live_menu(&mut self, ui: &mut Ui, theme: &Theme) {
        if WEB {
            return;
        }
        let ctx = ui.ctx().clone();
        let Some(Tab { stream: Some(stream), body, plots, .. }) = self.tabs.get_mut(self.active) else { return };
        let state = stream.state();
        let (word, color, text) = match &state {
            State::Open(text) => ("Live", theme.ink(theme::Ink::parse("green").unwrap()), text),
            State::Waiting(text) => ("Waiting", theme.warning(), text),
            State::Ended(text) => ("Ended", theme.overlay, text),
        };
        let mut save = false;
        let menu = theme::menu(ui, RichText::new(format!("● {word}")).color(color), |ui| {
            ui.set_min_width(210.0);
            ui.set_max_width(300.0);
            let faint = |t: &str| egui::Label::new(RichText::new(t).size(12.0).color(theme.subtext)).wrap();
            ui.add(faint(text));
            let rate = stream.lines.rate(source::now());
            if rate >= 1.0 {
                ui.add(faint(&format!("{} rows per second", crate::axis::grouped(rate.round(), 0))));
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(500));
            }
            if let (n @ 1.., last) = &stream.lines.odd {
                let lines = if *n == 1 { "line has".to_owned() } else { format!("{n} lines have") };
                ui.add(faint(&format!("{lines} no values: {last}")));
            }
            ui.separator();
            let ready = matches!(body, Body::Ready(_));
            save = ui.add_enabled(ready, Button::new("Save the rows as CSV …")).clicked();
            if matches!(state, State::Ended(_)) {
                if stream.address != Address::Input && ui.button("Connect again").clicked() {
                    stream.go_on(&ctx);
                }
            } else if ui.button("Stop").on_hover_text("Keeps the rows that have arrived").clicked() {
                stream.stop();
            }
        });
        menu.on_hover_text(text);
        if let Body::Ready(doc) = body
            && doc.x.as_ref().is_some_and(|x| x.sorted())
            && !doc.follows()
            && ui.button("Latest ⇥").on_hover_text("Go to the latest rows and follow them").clicked()
        {
            let (end, span) = (doc.full_view().1, doc.view.1 - doc.view.0);
            plots::look_at(doc, plots, (end - span, end));
        }
        if save {
            self.save_rows(&ctx, self.active);
        }
    }

    fn tab_menu(&self, ui: &mut Ui, i: usize) -> Option<Act> {
        let mut act = None;
        let alike = self.alike(i);
        if !alike.is_empty() {
            let text = format!("Join the {} with these columns", self.count(&alike));
            if ui.button(text).on_hover_text("Shows them as one timeline").clicked() {
                act = Some(Act::Join(alike));
            }
        }
        let tab = &self.tabs[i];
        let split = tab.joined.len() > 1 || !tab.joined.is_empty() && tab.doc().is_some_and(|d| d.joined > 1);
        if split && ui.button("Open the files on their own").clicked() {
            act = Some(Act::Split(i));
        }
        if ui.button("Close").clicked() {
            act = Some(Act::Close(i));
        }
        if self.tabs.len() > 1 && ui.button("Close the others").clicked() {
            act = Some(Act::CloseOthers(i));
        }
        act
    }

    /// A line of a menu. Whoever uses fingers has no keys for it.
    fn keyed(&self, text: impl Into<String>, key: &str) -> Button<'static> {
        let button = Button::new(text.into());
        if self.touch { button } else { button.shortcut_text(shortcut(key)) }
    }

    /// Laid out from the right. On a narrow screen, one menu has it all.
    fn menus(&mut self, ui: &mut Ui, theme: &Theme) {
        if !self.narrow && ui.button("?").on_hover_text("Controls").clicked() {
            self.show_controls = true;
        }
        theme::menu(ui, "View", |ui| {
            ui.set_width(228.0);
            scrolled(ui, 64.0, |ui| {
                if let Some(Tab { body: Body::Ready(doc), plots, .. }) = self.tabs.get_mut(self.active)
                    && doc.x.is_some()
                {
                    let listable = events::possible(doc);
                    let reset = Button::new("Reset zoom");
                    let reset = if self.touch { reset } else { reset.shortcut_text(shortcut("0")) };
                    if ui.add(reset).clicked() {
                        plots::reset(doc, plots);
                    }
                    let mark = if self.settings.fit_y { "✓ " } else { "" };
                    let fit = self.keyed(format!("{mark}Fit y to visible range"), "Y");
                    let what = "The y axes follow the part of the data that is in view";
                    if ui.add(fit).on_hover_text(what).clicked() {
                        self.toggle_fit();
                    }
                    theme::menu(ui, "Names", |ui| {
                        ui.set_min_width(190.0);
                        let now = self.settings.place(self.narrow);
                        for (place, name) in [
                            (Place::Beside, "Beside the plots"),
                            (Place::Above, "Above the plots"),
                            (Place::Inside, "In the plots, as a legend"),
                        ] {
                            if choice(ui, now == place, name).clicked() {
                                self.settings.place_names(self.narrow, place);
                            }
                        }
                    });
                    // A finger does not point at anything.
                    if !self.touch {
                        let mark = if self.settings.tooltip { "✓ " } else { "" };
                        let what = "A card next to the pointer has the values of the plot";
                        let values = Button::new(format!("{mark}Values at the pointer"));
                        if ui.add(values).on_hover_text(what).clicked() {
                            self.settings.tooltip ^= true;
                        }
                    }
                    if listable {
                        let mark = if self.settings.events { "✓ " } else { "" };
                        let text = format!("{mark}List of events");
                        let list = if WEB { Button::new(text) } else { self.keyed(text, "E") };
                        let what = "When states, bits and events began and how long they lasted";
                        if ui.add(list).on_hover_text(what).clicked() {
                            self.settings.events ^= true;
                        }
                    }
                    if let Body::Ready(doc) = &mut self.tabs[self.active].body
                        && doc.plots.iter().any(|p| p.hidden)
                    {
                        limits::show_plots(doc, ui);
                    }
                    if ui.add(self.keyed("Copy as image", "C")).clicked() {
                        self.copying = Copying::Soon;
                    }
                    ui.separator();
                }
                heading(ui, theme, "Theme");
                for (c, name) in Choice::ALL {
                    let r = choice(ui, self.settings.theme == c, name);
                    let dark = ui.input(|i| i.raw.system_theme) != Some(egui::Theme::Light);
                    sample(ui, c.theme(dark), r.rect);
                    if r.clicked() {
                        self.settings.theme = c;
                    }
                }
                if self.narrow {
                    ui.separator();
                    self.config_menu(ui);
                    if ui.button("Controls").clicked() {
                        self.show_controls = true;
                    }
                    if let Some(doc) = self.tabs.get(self.active).and_then(Tab::doc) {
                        ui.separator();
                        let facts = RichText::new(facts(doc).join(", ")).size(12.0).color(theme.overlay);
                        ui.add(egui::Label::new(facts).wrap());
                    }
                }
            });
        });
        if !self.narrow {
            self.config_menu(ui);
        }
    }

    fn config_menu(&mut self, ui: &mut Ui) {
        let Some(tab) = self.tabs.get_mut(self.active) else { return };
        let Body::Ready(doc) = &mut tab.body else { return };
        let mut apply = None;
        let mut reload = false;
        let auto = doc.config == Config::default();
        if WEB && doc.configs.is_empty() {
            return;
        }
        let label = if auto { "Config: automatic".to_owned() } else { format!("Config: {}", doc.config.name) };
        theme::menu(ui, label, |ui| {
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
                doc.choose(c);
            } else {
                let how = c.path.map_or(Open::Automatic, Open::Config);
                if tab.stream.is_some() {
                    tab.read_stream(&how);
                    if let Body::Ready(doc) = &mut tab.body {
                        doc.choose(doc.config.clone());
                    }
                } else {
                    tab.body = Body::Loading(Instant::now(), tab.load(ui.ctx(), how, false));
                }
            }
            (tab.plots, tab.next, tab.tail) = (PlotState::default(), None, None);
        } else if reload {
            self.reload(&ui.ctx().clone());
        }
    }

    fn save_dialog(&mut self, ctx: &egui::Context, theme: &Theme) {
        let Some(name) = &mut self.save_as else { return };
        let Some(Tab { body: Body::Ready(doc), stream, .. }) = self.tabs.get_mut(self.active) else { return };
        let mut done = false;
        let mut save = false;
        let mut found = false;
        let safe: String = name.trim().chars().map(|c| if r#"/\:*?"<>|"#.contains(c) { '_' } else { c }).collect();
        // Saving under the current name updates that file, wherever it is.
        let target = match &doc.config.path {
            Some(p) if doc.config.name == name.trim() => p.clone(),
            _ => config::config_dir().join(format!("{safe}.toml")),
        };
        // Saving writes out all of a config, so one that builds upon others would lose them.
        let builds = |c: &&Config| !c.included.is_empty() && c.path.as_ref() == Some(&target);
        let shared = doc.configs.iter().chain([&doc.config]).any(|c| builds(&c));
        let possible = !safe.is_empty() && !shared;
        let modal = dialog(ctx, "save").show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(RichText::new("Save view as config").font(semibold(16.0)).color(theme.text));
            ui.add_space(2.0);
            ui.label("Used automatically for files that have the same columns.");
            ui.add_space(10.0);
            let field = egui::TextEdit::singleline(name)
                .align(egui::Align2::LEFT_CENTER)
                .margin(vec2(10.0, 6.0))
                .hint_text("Name");
            let edit = ui.add(field.desired_width(f32::INFINITY));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                save = true;
            } else if !edit.has_focus() && ctx.memory(|m| m.focused().is_none()) {
                edit.request_focus();
            }
            let file = title(&target);
            let warning = if shared {
                format!("{file} includes other configs and stays as it is. Choose another name.")
            } else if target.exists() {
                format!("{file} exists and will be replaced, including its comments.")
            } else if !doc.config.included.is_empty() {
                format!("Will contain everything from {}, too.", listed(&doc.config.included))
            } else {
                String::new()
            };
            if !warning.is_empty() {
                ui.add_space(4.0);
                ui.colored_label(theme.warning(), warning);
            }
            ui.add_space(14.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                save |= ui.add_enabled(possible, primary(theme, "Save")).clicked();
                done = ui.add(Button::new("Cancel").min_size(vec2(72.0, 28.0))).clicked();
            });
        });
        if save && possible {
            let mut c = doc.to_config(name.trim());
            // It opens the stream again from the start page.
            if let Some(address) = stream.as_ref().map(|s| &s.address).filter(|a| **a != Address::Input) {
                c.source.get_or_insert_with(|| SourceConfig { url: vec![address.to_string()], ..Default::default() });
            }
            let text = match c.save(&target) {
                Ok(()) => {
                    c.path = Some(target.clone());
                    doc.config = c;
                    // A reload that is under way still has the old config.
                    doc.revision += 1;
                    (doc.configs, _) = config::available(Some(&doc.path));
                    found = true;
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
        if found {
            self.find_sources();
        }
    }

    fn source_dialog(&mut self, ctx: &egui::Context, theme: &Theme) {
        if WEB {
            return;
        }
        let Some(ask) = &mut self.ask else { return };
        let modal = dialog(ctx, "source").show(ctx, |ui| ask.show(ui, theme, primary(theme, "Load")));
        let closed = modal.should_close();
        match modal.inner {
            Some(ask::Answer::Open(request)) => {
                if let Err(e) = ask.keep_secrets() {
                    self.toast = Some((format!("Could not keep what is secret: {e}"), ctx.input(|i| i.time) + 6.0));
                }
                self.ask = None;
                self.open_request(ctx, request);
            }
            Some(ask::Answer::Cancel) => self.ask = None,
            None if closed => self.ask = None,
            None => {}
        }
    }

    fn connect_dialog(&mut self, ctx: &egui::Context, theme: &Theme) {
        if WEB {
            return;
        }
        let Some(connect) = &mut self.connect else { return };
        let modal = dialog(ctx, "connect").show(ctx, |ui| connect.show(ui, theme, primary(theme, "Open")));
        let closed = modal.should_close();
        if closed || modal.inner.is_some() {
            self.connect = None;
        }
        if let Some(connect::Answer::Open(address)) = modal.inner {
            self.open_stream(ctx, address, None, None);
        }
    }

    fn overlays(&mut self, ctx: &egui::Context, theme: &Theme) {
        self.save_dialog(ctx, theme);
        self.source_dialog(ctx, theme);
        self.connect_dialog(ctx, theme);
        self.leaving_dialog(ctx, theme);
        if self.show_controls {
            let modal = dialog(ctx, "controls").show(ctx, |ui| {
                ui.set_width((ctx.content_rect().width() - 64.0).min(430.0));
                let keys = KEYS.iter().filter(|(k, _)| !WEB || "OCY0".contains(k)).map(|(k, what)| {
                    let key = if *k == "⇥" { "Ctrl + Tab".to_owned() } else { shortcut(k) };
                    (key, *what)
                });
                let keys: Vec<_> = keys.collect();
                let mouse = MOUSE.map(|(k, what)| {
                    (if is_mac() { k.to_owned() } else { k.replace('⌘', "Ctrl").replace('⌥', "Alt") }, what)
                });
                let touch = TOUCH.map(|(k, what)| (k.to_owned(), what));
                let both = [("Mouse", &mouse[..]), ("Keyboard", &keys[..])];
                let shown = if self.touch { &[("Touch", &touch[..])][..] } else { &both[..] };
                let wide = ui.available_width() > 400.0;
                scrolled(ui, 88.0, |ui| {
                    for (n, (name, rows)) in shown.iter().enumerate() {
                        ui.add_space(if n > 0 { 14.0 } else { 0.0 });
                        ui.label(RichText::new(*name).font(semibold(15.0)).color(theme.text));
                        ui.add_space(4.0);
                        let grid = egui::Grid::new(name).num_columns(2).min_col_width(if wide { 190.0 } else { 130.0 });
                        grid.spacing(vec2(18.0, if self.touch { 9.0 } else { 5.0 })).show(ui, |ui| {
                            for (keys, what) in *rows {
                                ui.colored_label(theme.text, keys);
                                ui.label(*what);
                                ui.end_row();
                            }
                        });
                    }
                });
            });
            self.show_controls = !modal.should_close();
        }
        if !self.copying.is_clean() && self.toast.is_none() {
            self.offer(ctx, theme);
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
                        ui.set_max_width(ctx.content_rect().width() - 32.0);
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
            p.text(r.center(), Align2::CENTER_CENTER, "Drop to open", semibold(22.0), theme.text);
        }
    }

    fn event_list(&mut self, ui: &mut Ui, theme: &Theme) {
        let Tab { body: Body::Ready(doc), plots, .. } = &mut self.tabs[self.active] else { return };
        if !self.settings.events || !events::possible(doc) {
            return;
        }
        let frame = egui::Frame::new().fill(theme.window()).inner_margin(egui::Margin::symmetric(16, 6));
        let panel = egui::Panel::bottom("events").frame(frame).resizable(true).default_size(190.0);
        let close = panel.size_range(80.0..=ui.available_height() * 0.6).show(ui, |ui| {
            if self.copying.is_clean() {
                ui.visuals_mut().disabled_alpha = 1.0;
                ui.disable();
            }
            events::show(doc, plots, ui, theme)
        });
        if close.inner {
            self.settings.events = false;
        }
    }

    fn welcome(&mut self, ui: &mut Ui, theme: &Theme) {
        let row = if self.touch { 44.0 } else { 30.0 };
        let mut pick = None;
        let mut ask = None;
        #[cfg(target_arch = "wasm32")]
        let (heading, files) = ("Samples", crate::web::samples());
        #[cfg(not(target_arch = "wasm32"))]
        let (heading, files) = ("Recent", self.settings.recent.clone());
        let rows = files.len() as f32;
        let sources = self.sources.len() as f32;
        let height = if sources > 0.0 { 44.0 + sources * row } else { 0.0 };
        let height = height
            + if WEB { 260.0 } else { 282.0 }
            + if rows > 0.0 { 44.0 + rows * row } else { 0.0 }
            + if WEB { 54.0 } else { 0.0 };
        let mut all = egui::ScrollArea::vertical().auto_shrink(false);
        if self.touch {
            // By default, the first swipe of all would do nothing.
            let drag = egui::scroll_area::DragScroll::Always;
            all = all.scroll_source(egui::scroll_area::ScrollSource { drag, ..Default::default() });
        }
        let add = |ui: &mut Ui| {
            // A phone on its side is not high.
            let logo = if ui.available_height() < 380.0 { 48.0 } else { LOGO as f32 };
            ui.add_space(((ui.available_height() - height) * 0.42).max(8.0));
            ui.add(egui::Image::new(&self.logo).fit_to_exact_size(egui::Vec2::splat(logo)));
            ui.add_space(4.0);
            ui.label(RichText::new("Graph Dracula").font(semibold(28.0)).color(theme.text));
            ui.add_space(2.0);
            ui.label(if self.touch {
                "Plots CSV, Excel, Parquet and other files"
            } else {
                "Drop CSV, Excel, Parquet and other files here to plot them"
            });
            if WEB {
                ui.label("They stay on your device");
            }
            ui.add_space(14.0);
            if ui.add(primary(theme, "Open files …")).on_hover_text(shortcut("O")).clicked() {
                self.open_dialog(&ui.ctx().clone(), false);
            }
            ui.add_space(4.0);
            let join = RichText::new("Join files into one timeline …").size(12.0).color(theme.subtext);
            let join = ui.add(Button::new(join).frame(false)).on_hover_cursor(egui::CursorIcon::PointingHand);
            let hint = "For logs that are split into several files; folders open like that, too";
            if join.on_hover_text(hint).clicked() {
                self.open_dialog(&ui.ctx().clone(), true);
            }
            if !WEB {
                let live = RichText::new("Live stream …").size(12.0).color(theme.subtext);
                let live = ui.add(Button::new(live).frame(false)).on_hover_cursor(egui::CursorIcon::PointingHand);
                if live.on_hover_text("Plots what a serial port, TCP or UDP sends").clicked() {
                    self.connect = Some(Connect::new(ui.ctx(), &self.settings.streams));
                }
            }
            if sources > 0.0 {
                ui.add_space(26.0);
                ui.label(RichText::new("Sources").font(medium(12.0)).color(theme.overlay));
                ui.add_space(2.0);
                ui.spacing_mut().item_spacing.y = 0.0;
                for c in &self.sources {
                    let url = c.source.as_ref().and_then(|s| s.url.first()).map_or("", String::as_str);
                    let server = source::origin(url).and_then(|o| o.split_once("://")).map_or(url, |s| s.1);
                    if entry(ui, theme, row, &c.name, server) {
                        ask = Some(c.clone());
                    }
                }
            }
            if rows > 0.0 {
                ui.add_space(26.0);
                ui.label(RichText::new(heading).font(medium(12.0)).color(theme.overlay));
                ui.add_space(2.0);
            }
            ui.spacing_mut().item_spacing.y = 0.0;
            for p in &files {
                let folder = p.parent().and_then(Path::file_name).unwrap_or_default().to_string_lossy();
                if entry(ui, theme, row, &title(p), &folder) {
                    pick = Some(p.clone());
                }
            }
            if WEB {
                ui.add_space(18.0);
                links(ui);
            }
            ui.add_space(12.0);
        };
        all.show(ui, |ui| ui.vertical_centered(add));
        if let Some(p) = pick {
            self.open(&ui.ctx().clone(), p, None);
        } else if let Some(c) = ask {
            self.open_source(&ui.ctx().clone(), &c, false);
        }
    }
}

/// A line of the start page: a name, and where it is. Returns whether it was clicked.
fn entry(ui: &mut Ui, theme: &Theme, height: f32, name: &str, place: &str) -> bool {
    let (row, r) = ui.allocate_exact_size(vec2(ui.available_width().min(456.0) - 16.0, height), Sense::click());
    if ui.rect_contains_pointer(row) {
        ui.painter().rect_filled(row, 6.0, theme.surface0);
    }
    let name = names::cut(ui, name.to_owned(), medium(13.0), theme.text, row.width() * 0.6);
    let at = |x: f32, g: &egui::Galley| pos2(x, row.center().y - g.size().y / 2.0);
    let room = row.width() - name.size().x - 44.0;
    ui.painter().galley(at(row.left() + 12.0, &name), name, theme.text);
    let place = names::cut(ui, place.to_owned(), FontId::proportional(12.0), theme.overlay, room);
    ui.painter().galley(at(row.right() - 12.0 - place.size().x, &place), place, theme.overlay);
    r.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Says why a file did not open. Returns whether to try again and whether to close it.
fn failure(ui: &mut Ui, theme: &Theme, title: &str, path: &Path, reason: &str) -> (bool, bool) {
    let (mut again, mut close) = (false, false);
    ui.vertical_centered(|ui| {
        ui.add_space(ui.available_height() * 0.34);
        let head = format!("{title} did not open");
        ui.label(RichText::new(head).font(semibold(20.0)).color(theme.text));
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

/// For what may be higher than the screen of a phone. Of this, `other` is needed for something else.
fn scrolled(ui: &mut Ui, other: f32, add: impl FnOnce(&mut Ui)) {
    let room = ui.ctx().content_rect().height() - other;
    // Otherwise, 400 points are the most that a menu gets.
    ui.set_max_height(room);
    egui::ScrollArea::vertical().max_height(room).show(ui, add);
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

/// The logo at twice its size in points, which keeps it sharp on a Retina display.
fn logo(ctx: &egui::Context) -> egui::TextureHandle {
    let icon = crate::icon::draw(2 * LOGO);
    let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    ctx.load_texture("logo", image, egui::TextureOptions::LINEAR)
}

/// The name to suggest for a config of the current view.
fn config_name(doc: &Doc) -> String {
    let stem = || Path::new(&doc.file).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    match &doc.config {
        c if *c == Config::default() => stem(),
        c if c.included.is_empty() => c.name.clone(),
        c => format!("{} copy", c.name),
    }
}

/// The files that a config includes, as one would say it.
fn listed(included: &[String]) -> String {
    included.iter().map(|i| i.trim_end_matches('?')).collect::<Vec<_>>().join(" and ")
}

#[cfg(target_arch = "wasm32")]
fn load(ctx: &egui::Context, inputs: Vec<Input>, join: bool, how: Open, _: Amount) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    let wanted = crate::worker::Wanted::default();
    let inbox = wanted.inbox();
    js_sys::futures::spawn_local(async move {
        let docs = crate::worker::open(inputs, join, &how, inbox).await;
        let _ = tx.send((None, docs));
        ctx.request_repaint();
    });
    Loaded { rx, _wanted: wanted }
}

/// Loads what is not in files, or more of those that were like this before.
#[cfg(not(target_arch = "wasm32"))]
fn in_background(
    ctx: &egui::Context,
    stamp: Stamp,
    load: impl FnOnce() -> Result<Vec<Doc>, Failure> + Send + 'static,
) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send((stamp, load()));
        ctx.request_repaint();
    });
    Loaded { rx }
}

/// Only the desktop version can. Since nothing is called, the page is free of all that reads files, which its workers have.
#[cfg(target_arch = "wasm32")]
fn in_background(
    _: &egui::Context,
    stamp: Stamp,
    _: impl FnOnce() -> Result<Vec<Doc>, Failure> + Send + 'static,
) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let _ = tx.send((stamp, Err("Sources need the desktop app".to_owned().into())));
    Loaded { rx, _wanted: Default::default() }
}

/// Loads files, and no more than the `amount` if they are many.
#[cfg(not(target_arch = "wasm32"))]
fn load(ctx: &egui::Context, inputs: Vec<Input>, join: bool, how: Open, amount: Amount) -> Loaded {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        // From before reading, so that a change in the meantime is noticed.
        let files: Vec<PathBuf> = inputs.iter().map(|i| i.path.clone()).collect();
        let stamp = crate::watch::stamp(&files);
        let limits = |again| if again { Limits::here().patient() } else { Limits::here() };
        let docs = match amount {
            Amount::Part(folder, view) => folder.go_on(view, &how, true, Limits::here()),
            Amount::All => Doc::open_files(&inputs, join, &how),
            Amount::Fitting { again } => match Folder::open(&inputs, &how, limits(again)) {
                Ok(None) => Doc::open_files(&inputs, join, &how),
                found => found.map(|d| d.into_iter().collect()),
            },
        };
        let _ = tx.send((stamp, docs));
        ctx.request_repaint();
    });
    Loaded { rx }
}

/// Reads what was added to a file.
fn read_tail(ctx: &egui::Context, path: PathBuf, end: End) -> Tail {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let stamp = crate::watch::stamp(std::slice::from_ref(&path));
        let _ = tx.send((stamp, end.more(&path)));
        ctx.request_repaint();
    });
    rx
}

/// Whether this is a phone or a tablet, before there was any input.
fn starts_with_touch() -> bool {
    #[cfg(target_arch = "wasm32")]
    return crate::web::has_touch();
    #[cfg(not(target_arch = "wasm32"))]
    return false;
}

fn is_mac() -> bool {
    #[cfg(target_arch = "wasm32")]
    return crate::web::is_mac();
    #[cfg(not(target_arch = "wasm32"))]
    return cfg!(target_os = "macos");
}

/// The open tab is one surface with what is below the bar. The second result is whether to close the tab.
fn tab_button(ui: &mut Ui, theme: &Theme, id: u64, name: String, on: bool, room: f32) -> (egui::Response, bool) {
    const PAD: f32 = 11.0;
    let cross = ui.spacing().interact_size.y - 6.0;
    let color = if on { theme.text } else { theme.subtext };
    let around = PAD + 6.0 + cross + 6.0;
    let text = names::cut_middle(ui, name.clone(), medium(13.0), color, room - around);
    let size = vec2(around + text.size().x, ui.spacing().interact_size.y);
    let (r, _) = ui.allocate_exact_size(size, Sense::hover());
    // Only the bar itself clips it from above and below.
    let bottom = ui.clip_rect().bottom();
    let whole = r.with_min_y(r.top() - 2.0).with_max_y(bottom);
    let response = ui.interact(whole, ui.scope_id().with(id), Sense::click());
    let enabled = ui.is_enabled();
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, enabled, on, &name));
    // The cross covers a part of the tab, which stays lit.
    let lit = ui.rect_contains_pointer(whole) || response.has_focus();
    let painter = ui.painter();
    if on {
        let fill = theme.window();
        painter.rect_filled(whole, egui::CornerRadius { nw: 9, ne: 9, sw: 0, se: 0 }, fill);
        // The corners at the bottom curve outwards.
        for (x, side) in [(whole.left(), -EAR), (whole.right(), EAR)] {
            let ear = egui::Rect::from_two_pos(pos2(x, bottom), pos2(x + side, bottom - EAR));
            let painter = painter.with_clip_rect(ear.intersect(ui.clip_rect()));
            painter.rect_filled(ear, 0.0, fill);
            painter.circle_filled(pos2(x + side, bottom - EAR), EAR, theme.bar());
        }
    } else if lit {
        let fill = if theme.dark { theme.surface0.gamma_multiply(0.8) } else { theme.surface1.gamma_multiply(0.6) };
        painter.rect_filled(r.expand2(vec2(-2.0, 1.0)), 7.0, fill);
    }
    painter.galley(pos2(r.left() + PAD, r.center().y - text.size().y / 2.0), text, color);
    if !on && !lit {
        return (response, false);
    }
    let spot =
        egui::Rect::from_center_size(pos2(r.right() - 6.0 - cross / 2.0, r.center().y), egui::Vec2::splat(cross));
    // The keys close the open one.
    let hint = if WEB || !on { "Close".into() } else { shortcut("W") };
    let close = ui.interact(spot, response.id.with("close"), Sense::click()).on_hover_text(hint);
    close.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, "Close"));
    let hovered = close.hovered() || close.has_focus();
    if hovered {
        ui.painter().rect_filled(spot, 5.0, theme.surface1);
    }
    let stroke = egui::Stroke::new(1.3, if hovered { theme.text } else { theme.overlay });
    for arm in [vec2(3.2, 3.2), vec2(3.2, -3.2)] {
        ui.painter().line_segment([spot.center() - arm, spot.center() + arm], stroke);
    }
    (response, close.clicked())
}

/// A window with a column, which is filled while the names stand there.
fn fold_button(ui: &mut Ui, theme: &Theme, folded: bool) -> egui::Response {
    let size = egui::vec2(28.0, ui.spacing().interact_size.y);
    let (r, response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(r, 6.0, theme.surface1);
    }
    let icon = egui::Rect::from_center_size(r.center(), egui::vec2(15.0, 12.0));
    let column = icon.with_max_x(icon.left() + 5.5);
    let stroke = egui::Stroke::new(1.2, theme.subtext);
    if !folded {
        ui.painter().rect_filled(column, egui::CornerRadius { nw: 3, sw: 3, ne: 0, se: 0 }, theme.subtext);
    }
    ui.painter().rect_stroke(icon, 3.0, stroke, egui::StrokeKind::Inside);
    ui.painter().vline(column.right(), icon.y_range(), stroke);
    response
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

/// What is known about the file.
fn facts(doc: &Doc) -> Vec<String> {
    let mut parts = vec![
        format!("{} rows", crate::axis::grouped(doc.table.rows as f64, 0)),
        format!("{} columns", doc.columns.len()),
    ];
    if doc.joined > 1 && doc.feed.is_none() && doc.folder.is_none() {
        parts.push(format!("{} {}", doc.joined, if doc.several { "tables" } else { "files" }));
    }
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
    if let Some(crate::axis::XKind::Time { zone, dated: true, .. }) =
        doc.x.as_ref().filter(|x| x.zoned || doc.time.zone.is_some()).map(|x| x.kind)
    {
        parts.push(match zone {
            Zone::Local => "local time".into(),
            Zone::UTC => "UTC".into(),
            zone => format!("UTC{}", String::from(zone)),
        });
    }
    if !doc.live {
        parts.push(format!("loaded in {} ms", doc.load_time.as_millis()));
    }
    parts.extend(doc.remarks.iter().cloned());
    parts
}

/// What the user should know about how the file was read.
fn notes(doc: &Doc) -> Vec<&str> {
    let mut notes: Vec<&str> = doc.messages.iter().map(String::as_str).collect();
    notes.extend(doc.x.as_ref().and_then(|x| x.note.as_deref()));
    notes
}

/// A button for the notes about the file, if there are any. There is no room to write them out.
fn remarks(doc: &Doc, ui: &mut Ui, theme: &Theme) {
    let notes = notes(doc);
    if !notes.is_empty() {
        theme::menu(ui, RichText::new("!").font(semibold(14.0)).color(theme.warning()), |ui| {
            ui.set_max_width(260.0);
            notes.iter().for_each(|n| _ = ui.add(egui::Label::new(*n).wrap()));
        });
    }
}

fn is_part(doc: &Doc) -> bool {
    doc.folder.is_some()
}

/// Says how much of a folder is loaded. True if the user wants all of it.
fn folder_menu(folder: &Folder, loading: bool, ui: &mut Ui) -> bool {
    let mut whole = false;
    let (some, all) = folder.count();
    let menu = theme::menu(ui, format!("{some} of {all} files"), |ui| {
        ui.set_max_width(270.0);
        let text = "This folder is large, so only the files around the view are loaded. Zoom in or move to see others.";
        // The menu itself would stretch the lines.
        ui.vertical(|ui| ui.add(egui::Label::new(text).wrap()));
        ui.add_space(4.0);
        let (bytes, seconds) = folder.size();
        let gigabytes = bytes as f64 / 1e9;
        let size = if gigabytes < 1.0 { format!("{:.0} MB", gigabytes * 1e3) } else { format!("{gigabytes:.1} GB") };
        let time = crate::time::duration(seconds.ceil());
        let text = format!("Load all files ({size}, about {time})");
        whole = ui.add_enabled(!loading, Button::new(text)).clicked();
    });
    menu.on_hover_text("Only the files around the view are loaded");
    whole
}

/// The facts and notes, laid out from the right.
fn status(doc: &Doc, loading: bool, ui: &mut Ui, theme: &Theme) {
    let parts = facts(doc);
    let faint = |t: String| egui::Label::new(RichText::new(t).size(12.0).color(theme.overlay));
    ui.add_space(8.0);
    let first = if loading { "Loading …".to_owned() } else { parts[0].clone() };
    ui.add(faint(first)).on_hover_text(parts.join("\n"));
    let notes = notes(doc);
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
        self.narrow = ctx.content_rect().width() < NARROW;
        self.touch = ctx.input(|i| {
            let finger = i.events.iter().any(|e| matches!(e, egui::Event::Touch { .. }));
            let mouse = i.events.iter().any(|e| matches!(e, egui::Event::PointerMoved(_)));
            // Fingers move the pointer as well.
            finger || (self.touch && (i.any_touches() || !mouse))
        });
        let now = Some((std::ptr::from_ref(theme), self.touch, !self.tabs.is_empty()));
        if self.applied != now {
            theme.apply(&ctx, self.touch);
            self.applied = now;
            #[cfg(target_arch = "wasm32")]
            crate::web::set_background(theme.window(), self.bar(theme));
        }
        self.poll(&ctx);
        #[cfg(target_arch = "wasm32")]
        let (files, join) = crate::web::arrived(&ctx);
        #[cfg(not(target_arch = "wasm32"))]
        let files = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_owned()).collect::<Vec<_>>());
        #[cfg(not(target_arch = "wasm32"))]
        let join = false;
        if join {
            self.open_joined(&ctx, files.into_iter().map(Input::from), None);
        } else {
            self.open_all(&ctx, files, None);
        }
        self.shortcuts(&ctx);

        let window = theme.window();
        let bar = egui::Frame::new().fill(self.bar(theme)).inner_margin(egui::Margin::symmetric(8, 0));
        let height = ctx.global_style().spacing.interact_size.y + if self.touch { 8.0 } else { 16.0 };
        egui::Panel::top("top").exact_size(height).frame(bar).show_separator_line(false).show(ui, |ui| {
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
            self.event_list(ui, theme);
            let folded = self.settings.folds_names(self.narrow);
            let env = Env {
                theme,
                gpu: &self.gpu,
                fit_y: self.settings.fit_y,
                folded,
                legend: self.settings.names_inside,
                tooltip: self.settings.tooltip,
                touch: self.touch,
                compact: folded && self.narrow && self.touch,
                clean: self.copying.is_clean(),
                loading: self.tabs[self.active].next.is_some(),
                doc_id: self.tabs[self.active].id,
            };
            let (mut again, mut close) = (false, false);
            let tab = &mut self.tabs[self.active];
            let mut column = self.settings.names_width.unwrap_or(names::COLUMN);
            let frame = egui::Frame::new().fill(window);
            let tab_title = tab.title();
            let place = tab.source.as_ref().map_or(&tab.path, |s| &s.config).clone();
            let view = egui::CentralPanel::default().frame(frame).show(ui, |ui| match &mut tab.body {
                // Most files are there before a spinner would do more than flicker.
                Body::Loading(since, _) if since.elapsed().as_millis() < 150 => {
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
                }
                Body::Loading(..) => {
                    ui.centered_and_justified(|ui| ui.add(egui::Spinner::new().size(28.0).color(theme.accent())));
                }
                Body::Waiting => tab.stream.iter().for_each(|s| s.show_waiting(ui, theme)),
                Body::Failed(e) => (again, close) = failure(ui, theme, &tab_title, &place, e),
                Body::Ready(doc) if doc.x.is_none() => names::choose_x(doc, ui, theme),
                Body::Ready(doc) => plots::show(doc, &mut tab.plots, ui, &env, &mut column),
            });
            self.copy_picture(&ctx, view.response.rect);
            let request = self.tabs[self.active].source.clone().filter(|_| again);
            if let Some(config) = request.and_then(|r| Config::load(&r.config).ok()) {
                // Something about it was wrong, such as the password.
                self.close(self.active);
                self.open_source(&ctx, &config, true);
            } else if again {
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
