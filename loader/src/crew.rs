//! Several workers read a large text file together, see `csv::share` in the engine. The one that the page has started
//! gives the others one block after the other. They count its lines first, and read its cells once all blocks before it
//! are counted, since only then they know the number of its first row.

use crate::{Passed, scope, send};
use engine::{
    csv::share::{Plan, Rest},
    cut::Cut,
    parcel::Pack,
};
use js_sys::{Array, Reflect, Uint8Array};
use std::cell::RefCell;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use web_sys::{Event, File, MessageEvent, Worker, WorkerOptions, WorkerType};

/// Each one needs some memory, and more of them hardly make it faster.
const MOST: usize = 8;

/// One of the others.
pub struct Helper {
    plan: Plan,
    file: Passed,
    /// The block whose lines are counted.
    rest: Option<Rest>,
}

impl Helper {
    /// None if the message is from the page.
    pub fn new(request: &Array) -> Option<Self> {
        let plan = request.get(1).dyn_into::<Uint8Array>().ok()?.to_vec();
        let file = Passed::new(request.get(0).dyn_into().ok()?);
        Some(Self { plan: Plan::get(&mut Cut(&plan))?, file, rest: None })
    }

    /// The message has the number of a block, or of the first row in the one that is counted.
    pub fn go_on(&mut self, message: &JsValue) {
        let n = message.as_f64().unwrap_or_default() as usize;
        if let Some(rest) = self.rest.take() {
            return send(&self.plan.parse(&rest, n));
        }
        self.rest = self.plan.read(&self.file, n);
        let lines = self.rest.as_ref().map_or(JsValue::NULL, |r| (r.lines as f64).into());
        let _ = scope().post_message(&lines);
    }
}

enum Block {
    /// Nobody has read it yet.
    New,
    /// By which helper, and how many lines it has.
    Counted(usize, usize),
    /// Somebody reads its cells.
    Numbered,
    Found(Uint8Array),
}

struct Crew {
    plan: Plan,
    file: File,
    /// The others, and the block that each one has.
    helpers: Vec<(Worker, usize)>,
    blocks: Vec<Block>,
    /// How many blocks somebody has or had, how many have the number of their first row, and how many are finished.
    given: usize,
    numbered: usize,
    finished: usize,
    /// The first row of the next block that gets its number.
    row: usize,
    done: Box<dyn FnOnce(Option<Vec<Uint8Array>>)>,
}

thread_local! {
    static CREW: RefCell<Option<Crew>> = const { RefCell::new(None) };
}

impl Crew {
    /// Gives the next block to a helper, if there is one left.
    fn give(&mut self, helper: usize) -> Result<(), JsValue> {
        if self.given < self.blocks.len() {
            let (worker, block) = &mut self.helpers[helper];
            *block = self.given;
            self.given += 1;
            worker.post_message(&(*block as f64).into())?;
        }
        Ok(())
    }

    /// Returns whether all blocks are finished.
    fn hear(&mut self, helper: usize, said: JsValue) -> Result<bool, JsValue> {
        let (worker, block) = &self.helpers[helper];
        if said == JsValue::TRUE {
            // It has started.
            let mut plan = Vec::new();
            self.plan.put(&mut plan);
            worker.post_message(&Array::of2(&self.file, &Uint8Array::from(&plan[..])))?;
            self.give(helper)?;
        } else if let Some(lines) = said.as_f64() {
            self.blocks[*block] = Block::Counted(helper, lines as usize);
            while let Some(Block::Counted(by, lines)) = self.blocks.get(self.numbered) {
                self.helpers[*by].0.post_message(&(self.row as f64).into())?;
                self.row += lines;
                self.blocks[self.numbered] = Block::Numbered;
                self.numbered += 1;
            }
        } else {
            // Anything else than bytes is about something that went wrong.
            self.blocks[*block] = Block::Found(said.dyn_into()?);
            self.finished += 1;
            self.give(helper)?;
        }
        Ok(self.finished == self.blocks.len())
    }
}

/// Lets others read the blocks of a file. `done` gets what they found, or nothing if they could not.
pub fn read(plan: Plan, file: File, done: impl FnOnce(Option<Vec<Uint8Array>>) + 'static) {
    let blocks: Vec<_> = (0..plan.blocks()).map(|_| Block::New).collect();
    let most = (scope().navigator().hardware_concurrency() as usize).min(MOST).min(blocks.len());
    let helpers = (0..most).map(|k| Ok((start(k)?, 0))).collect::<Result<Vec<_>, JsValue>>();
    let good = helpers.is_ok() && most > 1;
    let (row, helpers, done) = (plan.rows, helpers.unwrap_or_default(), Box::new(done));
    CREW.set(Some(Crew { plan, file, helpers, blocks, given: 0, numbered: 0, finished: 0, row, done }));
    if !good {
        finish(false);
    }
}

/// Starts the program of this worker in another one, see `Job` in the app.
fn start(number: usize) -> Result<Worker, JsValue> {
    let options = WorkerOptions::new();
    options.set_type(WorkerType::Module);
    let worker = Worker::new_with_options(&scope().location().href(), &options)?;
    let message = Closure::<dyn FnMut(MessageEvent)>::new(move |e: MessageEvent| {
        match CREW.with_borrow_mut(|c| c.as_mut().map(|c| c.hear(number, e.data()))) {
            Some(Ok(true)) => finish(true),
            Some(Err(_)) => finish(false),
            _ => {}
        }
    });
    let error = Closure::<dyn FnMut(Event)>::new(|e: Event| {
        e.prevent_default();
        finish(false);
    });
    worker.set_onmessage(Some(message.as_ref().unchecked_ref()));
    worker.set_onerror(Some(error.as_ref().unchecked_ref()));
    // This worker ends when the file is loaded.
    message.forget();
    error.forget();
    worker.post_message(&Reflect::get(&scope(), &"program".into())?)?;
    Ok(worker)
}

fn finish(good: bool) {
    let Some(crew) = CREW.take() else { return };
    crew.helpers.iter().for_each(|(worker, _)| worker.terminate());
    let found = |b| if let Block::Found(data) = b { Some(data) } else { None };
    let all = crew.blocks.into_iter().map(found).collect::<Option<Vec<_>>>();
    (crew.done)(all.filter(|_| good));
}
