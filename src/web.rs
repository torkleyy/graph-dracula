//! The version that runs in a web page: its start, the files the page was given, and its settings.

use crate::{app::App, config, theme, worker};
use eframe::{
    egui,
    wasm_bindgen::{JsCast, JsValue, closure::Closure},
    web::storage,
};
use js_sys::futures::spawn_local;
use std::{
    cell::RefCell,
    panic,
    path::{Path, PathBuf},
    sync::LazyLock,
};
use web_sys::{CanvasRenderingContext2d, Document, File, HtmlCanvasElement, HtmlInputElement, Response};

/// The key of the settings in the storage of the browser.
const SETTINGS: &str = "graph-dracula";

/// Files next to the page.
const SAMPLES: [&str; 3] = ["samples/e-bike/ride_2025-06-14.csv", "samples/greenhouse.csv", "samples/spring.tsv"];

thread_local! {
    /// The files of the open tabs. Browsers only tell their names, so the paths here are made up.
    static OPEN: RefCell<Vec<(PathBuf, File)>> = const { RefCell::new(Vec::new()) };
    /// Files from the dialog that no tab has yet, and whether they are to be joined.
    static PICKED: RefCell<(Vec<File>, bool)> = const { RefCell::new((Vec::new(), false)) };
}

fn document() -> Document {
    web_sys::window().and_then(|w| w.document()).expect("a page")
}

pub fn start() {
    spawn_local(async {
        let runner = eframe::WebRunner::new();
        // The one of the runner writes to the console.
        let log = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            log(info);
            let report = format!("Please report it at {}/issues", env!("CARGO_PKG_REPOSITORY"));
            say(&format!("Graph Dracula stopped because of an internal error.\n\n{info}\n\n{report}"));
        }));
        if !shows_pixels() {
            return say(
                "This browser keeps pages from reading what they draw, which Graph Dracula needs for its texts. \
                        Allow this page to use canvas data, and reload it.",
            );
        }
        let canvas: HtmlCanvasElement = document().get_element_by_id("app").expect("a canvas").unchecked_into();
        // Texts are measured and drawn only once. Without the fonts, there are others.
        let fonts = document().fonts();
        for font in [400, 500, 600].map(|weight| fonts.load(&format!("{weight} 1em {}", theme::WEB_FONT))) {
            let _ = font.await;
        }
        let options =
            eframe::WebOptions { webgl_context_option: eframe::WebGlContextOption::WebGl2, ..Default::default() };
        let app = Box::new(|cc: &eframe::CreationContext| {
            Ok(Box::new(App::new(cc, Vec::new(), Vec::new(), None, false)) as Box<_>)
        });
        match runner.start(canvas.clone(), options, app).await {
            Ok(()) => {
                say("");
                // Only now, to leave the network to what the page shows first. If it fails, opening a file tries again.
                spawn_local(async { _ = worker::program().await });
                // For the keyboard shortcuts.
                let _ = canvas.focus();
            }
            Err(e) => say(&format!("Graph Dracula could not start. It needs a browser with WebGL 2.\n\n{e:?}")),
        }
    });
}

/// Whether a canvas without a drawing is empty. Against tracking, some browsers can be set to make up pixels instead.
fn shows_pixels() -> bool {
    let canvas = || document().create_element("canvas").ok()?.dyn_into::<HtmlCanvasElement>().ok();
    let context = canvas().and_then(|c| c.get_context("2d").ok()?);
    let image = context.map(|c| c.unchecked_into::<CanvasRenderingContext2d>().get_image_data(0.0, 0.0, 8.0, 8.0));
    image.is_some_and(|i| i.is_ok_and(|i| i.data().0.iter().all(|v| *v == 0)))
}

/// Shows a text instead of the app, or the app if it is empty.
fn say(text: &str) {
    if let Some(e) = document().get_element_by_id("message") {
        e.set_text_content(Some(text));
    }
}

/// Lets the user choose files, which `arrived` returns later.
pub fn pick(ctx: &egui::Context, join: bool) {
    let input: HtmlInputElement = document().create_element("input").expect("an element").unchecked_into();
    input.set_type("file");
    input.set_multiple(true);
    let (ctx, from) = (ctx.clone(), input.clone());
    let chosen = Closure::once_into_js(move || {
        let files = from.files();
        let files = files.iter().flat_map(|l| (0..l.length()).filter_map(|i| l.get(i))).collect();
        PICKED.set((files, join));
        ctx.request_repaint();
    });
    input.set_onchange(Some(chosen.unchecked_ref()));
    input.click();
}

/// Paths for the files that were dropped or chosen since the last call, and whether to join them.
pub fn arrived(ctx: &egui::Context) -> (Vec<PathBuf>, bool) {
    let (mut files, join) = PICKED.take();
    ctx.input(|i| files.extend(i.raw.dropped_files.iter().filter_map(|f| f.web_file().cloned())));
    (files.into_iter().map(path_for).collect(), join)
}

/// The path of a file that is open already, or a new one. Files from different folders may share a name.
fn path_for(file: File) -> PathBuf {
    let key = |f: &File| (f.name(), f.size().to_bits(), f.last_modified().to_bits());
    OPEN.with_borrow_mut(|open| {
        if let Some((path, _)) = open.iter().find(|(_, f)| key(f) == key(&file)) {
            return path.clone();
        }
        let name = PathBuf::from(file.name());
        let (stem, end) = (name.file_stem().unwrap_or_default(), name.extension().unwrap_or_default());
        let numbered = (2..).map(|n| PathBuf::from(format!("{} ({n})", stem.display())).with_added_extension(end));
        let mut paths = std::iter::once(name.clone()).chain(numbered);
        let path = paths.find(|p| open.iter().all(|(o, _)| o != p)).expect("a free number");
        open.push((path.clone(), file));
        path
    })
}

/// Has to be called when a tab closes.
pub fn forget(path: &Path) {
    OPEN.with_borrow_mut(|open| open.retain(|(p, _)| p != path));
}

/// The file or its content, or a text that says why there is none.
pub async fn file(path: &Path) -> JsValue {
    if let Some(sample) = SAMPLES.iter().find(|p| Path::new(p) == path) {
        return fetch(sample).await.unwrap_or_else(|| "The sample could not be downloaded.".into());
    }
    let file = OPEN.with_borrow(|open| open.iter().find(|(p, _)| p == path).map(|(_, f)| f.clone()));
    file.map_or("The file is closed.".into(), JsValue::from)
}

async fn fetch(address: &str) -> Option<JsValue> {
    let answer: Response = web_sys::window()?.fetch_with_str(address).await.ok()?.unchecked_into();
    let content = answer.ok().then(|| answer.array_buffer().ok())??.await.ok()?;
    Some(js_sys::Uint8Array::new(&content).into())
}

pub fn samples() -> Vec<PathBuf> {
    SAMPLES.iter().map(|p| p.into()).collect()
}

pub fn sample_config(path: &Path) -> Option<String> {
    let ours = path == Path::new("samples/e-bike").join(config::LOCAL_FILE);
    ours.then(|| include_str!("../samples/e-bike/graph-dracula.toml").into())
}

pub fn settings() -> String {
    storage::local_storage_get(SETTINGS).unwrap_or_default()
}

pub fn save_settings(text: &str) {
    storage::local_storage_set(SETTINGS, text);
}

pub fn set_title(title: &str) {
    document().set_title(title);
}

/// Colours what is around the app: the space beside the camera of a phone, and its bar at the top, which goes on in ours.
pub fn set_background(window: egui::Color32, bar: egui::Color32) {
    let [window, bar] = [window, bar].map(|c| format!("#{:02x}{:02x}{:02x}", c.r(), c.g(), c.b()));
    if let Some(body) = document().body() {
        let _ = body.set_attribute("style", &format!("background: {window}"));
    }
    if let Ok(Some(meta)) = document().query_selector("meta[name=theme-color]") {
        let _ = meta.set_attribute("content", &bar);
    }
}

/// The first choice of the user, such as `de-AT`.
pub fn language() -> String {
    web_sys::window().and_then(|w| w.navigator().language()).unwrap_or_default()
}

/// Whether the main way to point at something is a finger.
pub fn has_touch() -> bool {
    let query = web_sys::window().and_then(|w| w.match_media("(pointer: coarse)").ok().flatten());
    query.is_some_and(|q| q.matches())
}

pub fn is_mac() -> bool {
    static MAC: LazyLock<bool> = LazyLock::new(|| {
        let agent = web_sys::window().and_then(|w| w.navigator().user_agent().ok());
        agent.is_some_and(|a| a.contains("Mac"))
    });
    *MAC
}
