//! Loads files in a worker of the browser, so that the page goes on meanwhile. The worker runs this same program with
//! a memory of its own, which can have 4 GB like the one of the page, and is gone as a whole afterwards.

use crate::{
    doc::{Doc, Input, Open, Plan},
    load::{self, Choice, Failure, Loaded},
    timeline::has_times,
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
    rc::Rc,
    task::{Poll, Waker},
    thread::LocalKey,
    time::Duration,
};
use web_sys::{
    Blob, BlobPropertyBag, DedicatedWorkerGlobalScope, Event, File, FileReaderSync, MessageEvent, Response, Url,
    Worker, WorkerOptions, WorkerType,
};
use web_time::Instant;

const TOO_LARGE: &str = "This table is too large for the memory of the web version. The desktop version can open it.";
const CLOSED: &str = "The file is closed.";
const UNREADABLE: &str = "it may be a folder, or have changed since.";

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

#[derive(Clone)]
enum Said {
    Ready,
    Data(Uint8Array),
    End,
    /// It stopped because of an error in the program.
    Panic(String),
    /// It stopped for another reason, which the browser may give.
    Stopped(String),
}

/// What a worker has said and nobody has taken yet.
#[derive(Default)]
pub struct Inbox {
    said: VecDeque<Said>,
    waker: Option<Waker>,
    /// Nobody waits for the files any more.
    closed: bool,
}

impl Inbox {
    fn push(&mut self, said: Said) {
        self.said.push_back(said);
        self.waker.take().into_iter().for_each(Waker::wake);
    }
}

/// Somebody waits for files. Loading them ends when this is dropped.
#[derive(Default)]
pub struct Wanted(Rc<RefCell<Inbox>>);

impl Wanted {
    /// For the one who loads them.
    pub fn inbox(&self) -> Rc<RefCell<Inbox>> {
        self.0.clone()
    }
}

impl Drop for Wanted {
    fn drop(&mut self) {
        let mut inbox = self.0.borrow_mut();
        inbox.closed = true;
        inbox.waker.take().into_iter().for_each(Waker::wake);
    }
}

/// Places for work of which only some may go on at the same time.
struct Places {
    free: Cell<usize>,
    waiting: RefCell<Vec<Waker>>,
}

impl Places {
    const fn new(free: usize) -> Self {
        Self { free: Cell::new(free), waiting: RefCell::new(Vec::new()) }
    }
}

thread_local! {
    /// The script of the program. It is fetched at the start, since there may be another version or no network later.
    static PROGRAM: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Files that are read at the same time. Each one may take a lot of memory.
    static READING: Places = const { Places::new(2) };
    /// Tables that the page takes over. The memory for the next one can only be known when the one before is complete.
    static ARRIVING: Places = const { Places::new(1) };
}

struct Place(&'static LocalKey<Places>);

impl Place {
    async fn free(places: &'static LocalKey<Places>) -> Self {
        poll_fn(|cx| {
            places.with(|p| {
                if let Some(rest) = p.free.get().checked_sub(1) {
                    p.free.set(rest);
                    return Poll::Ready(Self(places));
                }
                p.waiting.borrow_mut().push(cx.waker().clone());
                Poll::Pending
            })
        })
        .await
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        let waiting = self.0.with(|p| {
            p.free.set(p.free.get() + 1);
            p.waiting.take()
        });
        waiting.into_iter().for_each(Waker::wake);
    }
}

/// Has to be called at the start of the page.
pub fn prepare() {
    js_sys::futures::spawn_local(async {
        let Some(window) = web_sys::window() else { return };
        let Ok(answer) = window.fetch_with_str(&SCRIPT.with(ImportMeta::url)).await else { return };
        let Some(text) = answer.unchecked_into::<Response>().text().ok() else { return };
        if let Some(text) = text.await.ok().and_then(|t| t.as_string()) {
            PROGRAM.set(Some(text));
        }
    });
}

/// An address for a script.
fn link(script: &str) -> Result<String, JsValue> {
    let kind = BlobPropertyBag::new();
    kind.set_type("text/javascript");
    let script = Blob::new_with_str_sequence_and_options(&Array::of1(&script.into()), &kind)?;
    Url::create_object_url_with_blob(&script)
}

/// A worker that is loading files.
struct Job {
    worker: Worker,
    inbox: Rc<RefCell<Inbox>>,
    links: Vec<String>,
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Closure<dyn FnMut(JsValue)>,
}

impl Job {
    fn new(inbox: Rc<RefCell<Inbox>>) -> Result<Self, JsValue> {
        let program = PROGRAM.with_borrow(|p| p.as_deref().map(link)).transpose()?;
        let start = link(&format!(
            "import init from {:?};
            self.onmessage = (e) => init({{ module_or_path: e.data }})
                .then(() => postMessage(true), (error) => setTimeout(() => {{ throw error; }}));",
            program.clone().unwrap_or_else(|| SCRIPT.with(ImportMeta::url))
        ))?;
        let options = WorkerOptions::new();
        options.set_type(WorkerType::Module);
        let worker = Worker::new_with_options(&start, &options)?;

        let to = inbox.clone();
        let message = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
            let said = match e.data() {
                d if d == JsValue::TRUE => Said::Ready,
                d if d.is_null() => Said::End,
                d => match d.as_string() {
                    Some(text) => Said::Panic(text),
                    None => Said::Data(d.unchecked_into()),
                },
            };
            to.borrow_mut().push(said);
        });
        let to = inbox.clone();
        let error = Closure::<dyn FnMut(JsValue)>::new(move |e: JsValue| {
            // There is no message if the script itself could not be loaded.
            let text = js_sys::Reflect::get(&e, &"message".into()).ok().and_then(|m| m.as_string());
            // Otherwise it would count as an error of the page.
            e.unchecked_ref::<Event>().prevent_default();
            to.borrow_mut().push(Said::Stopped(text.unwrap_or_default()));
        });
        worker.set_onmessage(Some(message.as_ref().unchecked_ref()));
        worker.set_onerror(Some(error.as_ref().unchecked_ref()));
        let links = program.into_iter().chain([start]).collect();
        let job = Self { worker, inbox, links, _message: message, _error: error };
        job.worker.post_message(&wasm_bindgen::module())?;
        Ok(job)
    }

    /// What it says next, or none if nobody waits for it any more.
    async fn next(&self) -> Option<Said> {
        poll_fn(|cx| {
            let mut inbox = self.inbox.borrow_mut();
            if inbox.closed {
                return Poll::Ready(None);
            }
            let said = inbox.said.pop_front();
            inbox.waker = Some(cx.waker().clone());
            said.map_or(Poll::Pending, |s| Poll::Ready(Some(s)))
        })
        .await
    }

    /// The bytes that come next, or none at the end.
    async fn data(&self) -> Result<Option<Vec<u8>>, String> {
        let said = self.next().await.ok_or(CLOSED)?;
        match said {
            Said::Data(d) => Ok(Some(d.to_vec())),
            Said::Ready | Said::End => Ok(None),
            Said::Panic(text) => Err(internal(&text)),
            Said::Stopped(text) => {
                // The reason may still be on its way.
                wait(50).await;
                let reason = self.inbox.borrow().said.iter().find_map(|s| match s {
                    Said::Panic(text) => Some(internal(text)),
                    _ => None,
                });
                Err(reason.unwrap_or_else(|| stopped(&text)))
            }
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.worker.terminate();
        self.links.iter().for_each(|l| _ = Url::revoke_object_url(l));
    }
}

/// What to say about a panic.
fn internal(text: &str) -> String {
    if text.contains("capacity overflow") {
        return TOO_LARGE.into();
    }
    let place = concat!(env!("CARGO_PKG_REPOSITORY"), "/issues");
    format!("Loading stopped because of an internal error. Please report it at {place}\n\n{text}")
}

/// What to say about an error that the browser tells.
fn stopped(text: &str) -> String {
    // Without memory, the program ends without a reason. Every browser has other words for that.
    let small = text.to_lowercase();
    match text {
        "" => "The browser could not load this in the background. Reload the page to try again.".into(),
        _ if ["unreachable", "memory", "allocation"].iter().any(|w| small.contains(w)) => TOO_LARGE.into(),
        _ => format!("Loading stopped: {text}"),
    }
}

/// Whether the page can have so many more bytes, of which some have to be in one piece.
fn has_room(whole: &[u64], bytes: u64) -> bool {
    const PART: u64 = 64 << 20;
    let parts = std::iter::repeat_n(PART, bytes.div_ceil(PART) as usize + 1);
    let mut all: Vec<Vec<u8>> = Vec::new();
    whole.iter().copied().chain(parts).all(|n| {
        let mut part = Vec::new();
        let good = usize::try_from(n).is_ok_and(|n| part.try_reserve_exact(n).is_ok());
        all.push(part);
        good
    })
}

/// Loads files like `load::load`. The place is for what the page does with them.
async fn load(
    inputs: Vec<Input>,
    join: bool,
    choice: &Choice,
    inbox: Rc<RefCell<Inbox>>,
) -> Result<(Vec<Loaded>, Place), Failure> {
    const LOST: &str = "The loaded table did not arrive.";
    let _place = Place::free(&READING).await;
    let files = inputs.iter().map(|i| crate::web::file(&i.path)).collect::<Array>();
    if let (1, Some(text)) = (inputs.len(), files.get(0).as_string()) {
        return Err(Failure { text, unreadable: true });
    }
    let refused = |e: JsValue| format!("The browser cannot load files in the background: {e:?}");
    let job = Job::new(inbox).map_err(refused)?;
    job.data().await?;

    let mut request = Vec::new();
    inputs.put(&mut request);
    join.put(&mut request);
    choice.put(&mut request);
    job.worker.post_message(&Array::of2(&Uint8Array::from(&request[..]), &files)).map_err(refused)?;
    let answer = job.data().await?.unwrap_or_default();
    let mut answer = Cut(&answer);
    if let Some(e) = Option::<Failure>::get(&mut answer).ok_or_else(|| LOST.to_owned())? {
        return Err(e);
    }
    let (size, mut all) = <(u64, Vec<Loaded>)>::get(&mut answer).ok_or_else(|| LOST.to_owned())?;
    let page = Place::free(&ARRIVING).await;
    let mut to = Receiver::new(all.iter().map(|l| &l.table))
        .filter(|_| has_room(&[], size))
        .ok_or_else(|| TOO_LARGE.to_owned())?;
    loop {
        // One at a time, so that the page can draw in between.
        job.worker.post_message(&JsValue::NULL).map_err(refused)?;
        let Some(piece) = job.data().await? else { break };
        to.add(&piece).ok_or_else(|| LOST.to_owned())?;
    }
    to.finish(all.iter_mut().map(|l| &mut l.table)).ok_or_else(|| LOST.to_owned())?;
    Ok((all, page))
}

async fn wait(ms: i32) {
    let mut start = |done: js_sys::Function, _| {
        let set = |w: web_sys::Window| w.set_timeout_with_callback_and_timeout_and_arguments_0(&done, ms);
        let _ = web_sys::window().map(set);
    };
    let _ = Promise::new(&mut start).await;
}

/// Lets the page draw and react if that was a while ago.
async fn breathe(last: &mut Instant) {
    // Nobody sees a hidden page, and browsers let it wait for up to a minute each time.
    let hidden = web_sys::window().and_then(|w| w.document()).is_some_and(|d| d.hidden());
    if last.elapsed() > BUSY && !hidden {
        wait(0).await;
        *last = Instant::now();
    }
}

/// Opens files like `Doc::open_files`.
pub async fn open(inputs: Vec<Input>, join: bool, how: &Open, inbox: Rc<RefCell<Inbox>>) -> Result<Vec<Doc>, Failure> {
    let start = Instant::now();
    let path = inputs.first().map(|i| i.path.clone()).unwrap_or_default();
    let plan = Plan::new(&path, how)?;
    let (loaded, _page) = load(inputs, join, &plan.choice, inbox.clone()).await?;
    let too_large = || Failure::from(TOO_LARGE.to_owned());
    let (mut docs, mut last) = (Vec::new(), start);
    for l in loaded {
        breathe(&mut last).await;
        // The times of all rows, their numbers and what becomes the x axis.
        let rows = l.table.rows as u64;
        let whole: &[u64] = if has_times(&l.table, &l.stats) { &[rows * 8, rows * 4] } else { &[] };
        if !has_room(whole, rows * 8) {
            return Err(too_large());
        }
        let mut doc = plan.document(l, start, None);
        loop {
            breathe(&mut last).await;
            if inbox.borrow().closed {
                return Err(CLOSED.to_owned().into());
            }
            if !has_room(&[], doc.next_size()) {
                return Err(too_large());
            }
            if !doc.finish_one() {
                break;
            }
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
