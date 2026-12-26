//! Loads files for the page of the web version, see `src/worker.rs` in the app.
#![cfg(target_arch = "wasm32")]

use engine::{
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
            Ok(file) => {
                let (number, size) = (FILES.with_borrow(Vec::len), file.size() as u64);
                FILES.with_borrow_mut(|f| f.push(file));
                Ok(Box::new(Passed { number, size }))
            }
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

/// Waits for the page to ask for files, and then for one piece after the other.
#[wasm_bindgen(start)]
pub fn serve() {
    let page: DedicatedWorkerGlobalScope = js_sys::global().unchecked_into();
    let to = page.clone();
    panic::set_hook(Box::new(move |info| _ = to.post_message(&info.to_string().into())));
    let (to, mut pieces) = (page.clone(), None::<Sender>);
    let ask = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
        let data = match &mut pieces {
            Some(p) => p.next(),
            None => {
                let (data, all) = answer(&e.data().unchecked_into());
                pieces = Some(all);
                Some(data)
            }
        };
        let _ = match data {
            Some(d) => {
                let d = Uint8Array::from(&d[..]);
                to.post_message_with_transfer(&d, &Array::of1(&d.buffer()))
            }
            None => to.post_message(&JsValue::NULL),
        };
    });
    page.set_onmessage(Some(ask.as_ref().unchecked_ref()));
    ask.forget();
}
