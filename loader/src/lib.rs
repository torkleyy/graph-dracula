//! Loads files for the page of the web version, see `src/worker.rs` in the app.
#![cfg(target_arch = "wasm32")]

mod crew;

use engine::{
    csv::share,
    cut::Cut,
    load::{self, Choice, Failure, Input, VERSION},
    parcel::{Pack, Sender},
    source::Source,
};
use js_sys::{Array, Uint8Array};
use std::{borrow::Cow, cell::RefCell, io, panic};
use wasm_bindgen::{JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use web_sys::{DedicatedWorkerGlobalScope, File, FileReaderSync, MessageEvent};

const UNREADABLE: &str = "it may be a folder, or have changed since.";
const OTHER_VERSION: &str = "There is a new version of Graph Dracula. Reload the page to open files.";

thread_local! {
    static FILES: RefCell<Vec<File>> = const { RefCell::new(Vec::new()) };
}

/// A file that the page has passed on, by its number.
struct Passed {
    number: usize,
    size: u64,
}

impl Passed {
    fn new(file: File) -> Self {
        let (number, size) = (FILES.with_borrow(Vec::len), file.size() as u64);
        FILES.with_borrow_mut(|f| f.push(file));
        Self { number, size }
    }
}

impl Source for Passed {
    fn size(&self) -> u64 {
        self.size
    }

    fn read(&self, at: u64, n: usize) -> io::Result<Cow<'_, [u8]>> {
        let read = || -> Result<Vec<u8>, JsValue> {
            let file = FILES.with_borrow(|f| f[self.number].clone());
            let end = at.saturating_add(n as u64).min(self.size);
            let part = file.slice_with_f64_and_f64(at.min(end) as f64, end as f64)?;
            Ok(Uint8Array::new(&FileReaderSync::new()?.read_as_array_buffer(&part)?.into()).to_vec())
        };
        read().map(Cow::Owned).map_err(|_| io::Error::other(UNREADABLE))
    }
}

/// Loads what a message asks for: how to load, and for each file its content or why there is none.
fn answer(request: &Array) -> (Vec<u8>, Sender) {
    let how = Uint8Array::from(request.get(0)).to_vec();
    let mut how = Cut(&how);
    // The page may be older than this program, which it fetches later.
    let same = String::get(&mut how).is_some_and(|v| v == VERSION);
    let how = same.then(|| <(Vec<Input>, (bool, Choice))>::get(&mut how)).flatten();
    let Some((inputs, (join, choice))) = how else { return failed(OTHER_VERSION.to_owned().into()) };
    let mut files: Vec<load::File> = Vec::new();
    for (input, content) in inputs.into_iter().zip(Array::from(&request.get(1)).iter()) {
        let content: Result<Box<dyn Source + Send>, String> = match content.dyn_into::<File>() {
            Ok(file) => Ok(Box::new(Passed::new(file))),
            Err(other) => match other.as_string() {
                Some(e) => Err(e),
                None => Ok(Box::new(Uint8Array::from(other).to_vec())),
            },
        };
        files.push((input, content));
    }
    let mut out = Vec::new();
    match load::load(files, join, &choice) {
        Ok(loaded) => {
            let pieces = Sender::new(loaded.iter().map(|l| &l.table));
            None::<Failure>.put(&mut out);
            pieces.size().put(&mut out);
            loaded.put(&mut out);
            (out, pieces)
        }
        Err(e) => failed(e),
    }
}

fn failed(why: Failure) -> (Vec<u8>, Sender) {
    let mut out = Vec::new();
    Some(why).put(&mut out);
    (out, Sender::new(std::iter::empty()))
}

/// What a message is about.
enum Task {
    /// The first one tells.
    None,
    /// The page asks for one piece after the other.
    Send(Sender),
    /// Another worker needs help.
    Help(crew::Helper),
}

thread_local! {
    static TASK: RefCell<Task> = const { RefCell::new(Task::None) };
}

fn scope() -> DedicatedWorkerGlobalScope {
    js_sys::global().unchecked_into()
}

/// Sends bytes, without a copy on the way.
fn send(data: &[u8]) {
    let data = Uint8Array::from(data);
    let _ = scope().post_message_with_transfer(&data, &Array::of1(&data.buffer()));
}

/// Loads files for the page. Others help with a large one.
fn load(request: Array) {
    let files = Array::from(&request.get(1));
    let file = files.get(0).dyn_into::<File>().ok().filter(|_| files.length() == 1);
    if file.is_some() {
        share::offer();
    }
    let give = |(data, pieces): (Vec<u8>, Sender)| {
        TASK.set(Task::Send(pieces));
        send(&data);
    };
    let first = answer(&request);
    let (Some((plan, samples)), Some(file)) = (share::plan(), file) else { return give(first) };
    crew::read(plan, file, move |blocks| {
        if let Some(blocks) = blocks {
            // Only one after the other, since the memory of this program may not have room for all.
            share::found(samples, blocks.into_iter().map(|b| b.to_vec()));
        }
        give(answer(&request));
    });
}

/// Waits for the page or another worker to say what to do.
#[wasm_bindgen(start)]
pub fn serve() {
    panic::set_hook(Box::new(|info| _ = scope().post_message(&info.to_string().into())));
    let ask = Closure::<dyn FnMut(MessageEvent)>::new(|e: MessageEvent| match TASK.replace(Task::None) {
        Task::None => {
            let request: Array = e.data().unchecked_into();
            match crew::Helper::new(&request) {
                Some(helper) => TASK.set(Task::Help(helper)),
                None => load(request),
            }
        }
        Task::Send(mut pieces) => {
            match pieces.next() {
                Some(d) => send(&d),
                None => _ = scope().post_message(&JsValue::NULL),
            }
            TASK.set(Task::Send(pieces));
        }
        Task::Help(mut helper) => {
            helper.go_on(&e.data());
            TASK.set(Task::Help(helper));
        }
    });
    scope().set_onmessage(Some(ask.as_ref().unchecked_ref()));
    ask.forget();
}
