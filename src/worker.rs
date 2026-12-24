//! Loads files in a worker of the browser, so that the page goes on meanwhile. The worker runs this same program with
//! a memory of its own, which can have 4 GB like the one of the page, and is gone as a whole afterwards.

use crate::{
    csv::Table,
    doc::{Doc, Input, Open, Plan},
    load::{self, Choice, Failure, Loaded},
};
use eframe::wasm_bindgen::{self, JsCast, JsValue, closure::Closure, prelude::wasm_bindgen};
use engine::{
    cut::Cut,
    parcel::{Pack, Receiver, Sender},
    source::Source,
};
use js_sys::{Array, Promise, Uint8Array};
use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::poll_fn,
    io, panic,
    path::{Path, PathBuf},
    rc::{Rc, Weak},
    task::{Poll, Waker},
    time::Duration,
};
use web_sys::{
    Blob, BlobPropertyBag, DedicatedWorkerGlobalScope, ErrorEvent, File, FileReaderSync, MessageEvent, Url, Worker,
    WorkerOptions, WorkerType,
};
use web_time::Instant;

const TOO_LARGE: &str = "This table is too large for the memory of the web version. The desktop version can open it.";
const UNREADABLE: &str = "The browser could not read this file. It may be a folder, or have changed since.";

/// Files that are read at the same time. Each one may take a lot of memory.
const AT_ONCE: usize = 2;
/// The page shows nothing new for about this long.
const BUSY: Duration = Duration::from_millis(30);

#[wasm_bindgen]
extern "C" {
    type ImportMeta;
    #[wasm_bindgen(method, getter)]
    fn url(this: &ImportMeta) -> String;
    /// What JavaScript calls `import.meta`: here, that of the script which starts the program.
    #[wasm_bindgen(thread_local_v2, js_namespace = import, js_name = meta)]
    static SCRIPT: ImportMeta;
}

// ---------------------------------------------------------------- the page

enum Said {
    Ready,
    Data(Uint8Array),
    End,
    /// It stopped because of an error in the program.
    Panic(String),
    /// It stopped for another reason, which the browser gives.
    Stopped(String),
    /// Nobody wants the file any more.
    Closed,
}

/// What a worker has said and nobody has taken yet.
#[derive(Default)]
struct Inbox {
    said: VecDeque<Said>,
    waker: Option<Waker>,
}

impl Inbox {
    fn push(&mut self, said: Said) {
        self.said.push_back(said);
        self.waker.take().into_iter().for_each(Waker::wake);
    }
}

/// Some files, and what their worker has said.
type Loading = (Vec<PathBuf>, Weak<RefCell<Inbox>>);

thread_local! {
    /// The files that are being loaded.
    static LOADING: RefCell<Vec<Loading>> = const { RefCell::new(Vec::new()) };
    static RUNNING: Cell<usize> = const { Cell::new(0) };
    static WAITING: RefCell<Vec<Waker>> = const { RefCell::new(Vec::new()) };
}

/// A worker that is loading files.
struct Job {
    worker: Worker,
    inbox: Rc<RefCell<Inbox>>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Closure<dyn FnMut(ErrorEvent)>,
}

/// One of the places for a worker.
struct Slot;

impl Slot {
    async fn free() -> Self {
        poll_fn(|cx| {
            if RUNNING.get() < AT_ONCE {
                RUNNING.set(RUNNING.get() + 1);
                return Poll::Ready(Self);
            }
            WAITING.with_borrow_mut(|w| w.push(cx.waker().clone()));
            Poll::Pending
        })
        .await
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        RUNNING.set(RUNNING.get() - 1);
        WAITING.take().into_iter().for_each(Waker::wake);
    }
}

impl Job {
    fn new(paths: Vec<PathBuf>) -> Result<Self, JsValue> {
        // The script has another name in every version, so there can be no file that names it.
        let script = format!(
            "import init from {:?};
            self.onmessage = (e) => init({{ module_or_path: e.data }})
                .then(() => postMessage(true), (error) => setTimeout(() => {{ throw error; }}));",
            SCRIPT.with(ImportMeta::url)
        );
        let kind = BlobPropertyBag::new();
        kind.set_type("text/javascript");
        let url = Url::create_object_url_with_blob(&Blob::new_with_str_sequence_and_options(
            &Array::of1(&script.into()),
            &kind,
        )?)?;
        let options = WorkerOptions::new();
        options.set_type(WorkerType::Module);
        let worker = Worker::new_with_options(&url, &options)?;

        let inbox = Rc::<RefCell<Inbox>>::default();
        let (to, link) = (inbox.clone(), url);
        let message = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            let said = match e.data() {
                d if d == JsValue::TRUE => {
                    let _ = Url::revoke_object_url(&link);
                    Said::Ready
                }
                d if d.is_null() => Said::End,
                d => match d.as_string() {
                    Some(text) => Said::Panic(text),
                    None => Said::Data(d.unchecked_into()),
                },
            };
            to.borrow_mut().push(said);
        });
        let to = inbox.clone();
        let error = Closure::<dyn FnMut(ErrorEvent)>::new(move |e: ErrorEvent| {
            // Otherwise it would count as one of the page.
            e.prevent_default();
            to.borrow_mut().push(Said::Stopped(e.message()));
        });
        worker.set_onmessage(Some(message.as_ref().unchecked_ref()));
        worker.set_onerror(Some(error.as_ref().unchecked_ref()));
        LOADING.with_borrow_mut(|l| {
            l.retain(|(_, inbox)| inbox.strong_count() > 0);
            l.push((paths, Rc::downgrade(&inbox)));
        });
        let job = Self { worker, inbox, _message: message, _error: error };
        job.worker.post_message(&wasm_bindgen::module())?;
        Ok(job)
    }

    async fn next(&self) -> Said {
        poll_fn(|cx| {
            let mut inbox = self.inbox.borrow_mut();
            let said = inbox.said.pop_front();
            inbox.waker = Some(cx.waker().clone());
            said.map_or(Poll::Pending, Poll::Ready)
        })
        .await
    }

    /// The bytes that come next, or none at the end.
    async fn data(&self) -> Result<Option<Vec<u8>>, String> {
        match self.next().await {
            Said::Data(d) => Ok(Some(d.to_vec())),
            Said::Ready | Said::End => Ok(None),
            Said::Closed => Err("The file is closed.".into()),
            // What is left of an error when there was no memory for more than the end of the program.
            Said::Stopped(text) if text.contains("unreachable") => Err(TOO_LARGE.into()),
            Said::Panic(text) if text.contains("capacity overflow") => Err(TOO_LARGE.into()),
            Said::Stopped(text) => Err(format!("Loading stopped: {text}")),
            Said::Panic(text) => {
                let place = concat!(env!("CARGO_PKG_REPOSITORY"), "/issues");
                Err(format!("Loading stopped because of an internal error. Please report it at {place}\n\n{text}"))
            }
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.worker.terminate();
    }
}

/// Has to be called when nobody needs a file any more. Loading it then ends.
pub fn forget(path: &Path) {
    LOADING.with_borrow(|l| {
        for inbox in l.iter().filter(|(paths, _)| paths.iter().any(|p| p == path)).filter_map(|l| l.1.upgrade()) {
            inbox.borrow_mut().push(Said::Closed);
        }
    });
}

/// Whether the page can have so much more memory.
fn has_room(bytes: u64) -> bool {
    const PART: usize = 64 << 20;
    let mut parts: Vec<Vec<u8>> = Vec::new();
    (0..bytes.div_ceil(PART as u64)).all(|_| {
        let mut part = Vec::new();
        let good = part.try_reserve_exact(PART).is_ok();
        parts.push(part);
        good
    })
}

/// Loads files like `load::load`.
async fn load(inputs: Vec<Input>, join: bool, choice: &Choice) -> Result<Vec<Loaded>, Failure> {
    let _slot = Slot::free().await;
    let files = inputs.iter().map(|i| crate::web::file(&i.path)).collect::<Array>();
    if let (1, Some(text)) = (inputs.len(), files.get(0).as_string()) {
        return Err(Failure { text, unreadable: true });
    }
    let paths = inputs.iter().map(|i| i.path.clone()).collect();
    let refused = |e: JsValue| format!("The browser cannot load files in the background: {e:?}");
    let job = Job::new(paths).map_err(refused)?;
    job.data().await?;

    let mut request = Vec::new();
    inputs.put(&mut request);
    join.put(&mut request);
    choice.put(&mut request);
    job.worker.post_message(&Array::of2(&Uint8Array::from(&request[..]), &files)).map_err(refused)?;
    let answer = job.data().await?.unwrap_or_default();
    let mut answer = Cut(&answer);
    let read = "The loaded table did not arrive.";
    if let Some(e) = Option::<Failure>::get(&mut answer).ok_or_else(|| read.to_owned())? {
        return Err(e);
    }
    let (size, mut all) = <(u64, Vec<Loaded>)>::get(&mut answer).ok_or_else(|| read.to_owned())?;
    // To draw the values quickly, the page also keeps the least and the greatest one of every 32.
    let extra = |t: &Table| t.rows as u64 * (t.columns.len() as u64 / 2 + 8);
    if !has_room(size + all.iter().map(|l| extra(&l.table)).sum::<u64>()) {
        return Err(TOO_LARGE.to_owned().into());
    }
    let mut tables: Vec<&mut Table> = all.iter_mut().map(|l| &mut l.table).collect();
    let mut to = Receiver::default();
    loop {
        // One at a time, so that the page can draw in between.
        job.worker.post_message(&JsValue::NULL).map_err(refused)?;
        let Some(piece) = job.data().await? else { break };
        to.add(&piece, &mut tables).ok_or_else(|| read.to_owned())?;
    }
    to.finish(&mut tables).ok_or_else(|| read.to_owned())?;
    Ok(all)
}

/// Lets the page draw and react if that was a while ago.
async fn breathe(last: &mut Instant) {
    if last.elapsed() > BUSY {
        let mut wait = |done: js_sys::Function, _| {
            let _ = web_sys::window().map(|w| w.set_timeout_with_callback(&done));
        };
        let _ = Promise::new(&mut wait).await;
        *last = Instant::now();
    }
}

/// Opens files like `Doc::open_files`.
pub async fn open(inputs: Vec<Input>, join: bool, how: &Open) -> Result<Vec<Doc>, Failure> {
    let start = Instant::now();
    let path = inputs.first().map(|i| i.path.clone()).unwrap_or_default();
    let plan = Plan::new(&path, how)?;
    let loaded = load(inputs, join, &plan.choice).await?;
    let (mut docs, mut last) = (Vec::new(), start);
    for l in loaded {
        breathe(&mut last).await;
        let mut doc = plan.document(l, start);
        breathe(&mut last).await;
        while doc.finish_one() {
            breathe(&mut last).await;
        }
        docs.push(doc);
    }
    docs.iter_mut().for_each(|d| d.load_time = start.elapsed());
    Ok(docs)
}

// ---------------------------------------------------------------- the worker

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
    let (inputs, join, choice) = <(Vec<Input>, (bool, Choice))>::get(&mut Cut(&how))
        .map(|(inputs, (join, choice))| (inputs, join, choice))
        .expect("a request from this version");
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
        Err(e) => {
            Some(e).put(&mut out);
            (out, Sender::new(std::iter::empty()))
        }
    }
}

/// Starts the program in a worker: waits for the page to ask for files, and then for one piece after the other.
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
