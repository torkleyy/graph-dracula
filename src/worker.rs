//! Loads files in a worker of the browser, so that the page goes on meanwhile. The worker runs the program in `loader`
//! with a memory of its own, which can have 4 GB like the one of the page, and is gone as a whole afterwards.

use crate::{
    doc::{Doc, Open, Plan},
    load::{Choice, Failure, Input, Loaded, VERSION},
    timeline::has_times,
};
use eframe::wasm_bindgen::{JsCast, JsValue, closure::Closure};
use engine::{
    cut::Cut,
    parcel::{Pack, Receiver},
};
use js_sys::{Array, Promise, Uint8Array, WebAssembly, futures::future_to_promise};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    future::poll_fn,
    rc::Rc,
    task::{Poll, Waker},
    thread::LocalKey,
    time::Duration,
};
use web_sys::{
    Blob, BlobPropertyBag, Event, MessageEvent, RequestCache, RequestInit, Response, Url, Worker, WorkerOptions,
    WorkerType,
};
use web_time::Instant;

const TOO_LARGE: &str = "This table is too large for the memory of the web version. The desktop version can open it.";
const CLOSED: &str = "The file is closed.";

/// The page shows nothing new for about this long.
const BUSY: Duration = Duration::from_millis(30);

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
    /// The program for the workers: its script and its WebAssembly.
    static PROGRAM: RefCell<Option<Promise>> = const { RefCell::new(None) };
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

/// The program for the workers. It is fetched at the start, since there may be another version or no network later.
pub async fn program() -> Result<Array, JsValue> {
    let fetched = || future_to_promise(async { Promise::all(&Array::of2(&script(), &module())).await });
    let program = PROGRAM.with_borrow_mut(|p| p.get_or_insert_with(fetched).clone());
    // After a failure, the next file tries again.
    Ok(program.await.inspect_err(|_| PROGRAM.set(None))?.unchecked_into())
}

async fn fetch(end: &str) -> Result<Response, JsValue> {
    let how = RequestInit::new();
    // The version keeps the browser from taking an old one out of its cache. Without one, it has to ask.
    how.set_cache(if VERSION.is_empty() { RequestCache::NoCache } else { RequestCache::Default });
    let window = web_sys::window().ok_or("no page")?;
    let answer = window.fetch_with_str_and_init(&format!("loader{end}?{VERSION}"), &how).await?;
    let answer: Response = answer.unchecked_into();
    if answer.ok() { Ok(answer) } else { Err(format!("{} {}", answer.status(), answer.status_text()).into()) }
}

fn script() -> Promise {
    future_to_promise(async { fetch(".js").await?.text()?.await })
}

fn module() -> Promise {
    future_to_promise(async {
        let answer = fetch("_bg.wasm").await?;
        // Browsers can only compile it on the way if the server knows what it is.
        if answer.headers().get("content-type")?.is_some_and(|t| t.starts_with("application/wasm")) {
            return WebAssembly::compile_streaming(&Promise::resolve(&JsValue::from(answer))).await;
        }
        WebAssembly::compile(&answer.array_buffer()?.await?).await
    })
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
    links: [String; 2],
    _message: Closure<dyn FnMut(MessageEvent)>,
    _error: Closure<dyn FnMut(JsValue)>,
}

impl Job {
    async fn new(inbox: Rc<RefCell<Inbox>>) -> Result<Self, JsValue> {
        let program = program().await?;
        let script = link(&program.get(0).as_string().unwrap_or_default())?;
        let start = link(&format!(
            "import init from {script:?};
            self.onmessage = (e) => init({{ module_or_path: self.program = e.data }})
                .then(() => postMessage(true), (error) => setTimeout(() => {{ throw error; }}));"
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
        let job = Self { worker, inbox, links: [script, start], _message: message, _error: error };
        job.worker.post_message(&program.get(1))?;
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
    let files = Array::new();
    for i in &inputs {
        files.push(&crate::web::file(&i.path).await);
    }
    if let (1, Some(text)) = (inputs.len(), files.get(0).as_string()) {
        return Err(Failure { text, unreadable: true });
    }
    let refused = |e: JsValue| {
        let why = e.as_string().unwrap_or_else(|| format!("{e:?}"));
        format!("The browser cannot load files in the background: {why}")
    };
    let job = Job::new(inbox).await.map_err(refused)?;
    job.data().await?;

    let mut request = Vec::new();
    VERSION.to_owned().put(&mut request);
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
