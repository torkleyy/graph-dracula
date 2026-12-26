use std::{
    cell::Cell,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

/// How many threads are worth starting. A web page has only its own.
pub fn cores() -> usize {
    if cfg!(target_arch = "wasm32") { 1 } else { std::thread::available_parallelism().map_or(4, |c| c.get()) }
}

/// The threads that work on something now.
static BUSY: AtomicUsize = AtomicUsize::new(0);

thread_local! {
    /// Whether this is one of them.
    static WORKS: Cell<bool> = const { Cell::new(false) };
}

/// Counts a thread as busy for as long as this exists.
struct Busy;

impl Drop for Busy {
    fn drop(&mut self) {
        WORKS.set(false);
        BUSY.fetch_sub(1, Ordering::Relaxed);
    }
}

/// How many threads there is a core for, with the current one. While many files load at once, each has only this one.
pub fn free() -> usize {
    (cores() + WORKS.get() as usize).saturating_sub(BUSY.load(Ordering::Relaxed)).max(1)
}

/// Runs `f(0..n)` on all cores and returns the results in order.
pub fn map<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    run(n, free(), f)
}

/// The same for work that takes about as long as adding up so many numbers. Starting a thread for less takes longer.
pub fn map_some<T: Send>(n: usize, numbers: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    run(n, free().min(numbers >> 18), f)
}

fn run<T: Send>(n: usize, threads: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    let threads = threads.min(n);
    // The compiler knows the first part, and leaves out the rest for the web.
    if cfg!(target_arch = "wasm32") || threads <= 1 {
        return (0..n).map(f).collect();
    }
    let next = AtomicUsize::new(0);
    let out = Mutex::new(Vec::with_capacity(n));
    let work = || {
        loop {
            let i = next.fetch_add(1, Ordering::Relaxed);
            if i >= n {
                return;
            }
            let v = f(i);
            out.lock().unwrap().push((i, v));
        }
    };
    let counted = WORKS.get();
    BUSY.fetch_add(threads - counted as usize, Ordering::Relaxed);
    std::thread::scope(|s| {
        for _ in 1..threads {
            s.spawn(|| {
                WORKS.set(true);
                let _busy = Busy;
                work();
            });
        }
        // This one would only wait otherwise.
        WORKS.set(true);
        let _busy = (!counted).then(|| Busy);
        work();
    });
    let mut out = out.into_inner().unwrap();
    out.sort_unstable_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, v)| v).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_results_come_in_order() {
        let sum = |i: usize| map(i % 7, |k| map_some(3, usize::MAX, |j| i * k + j).iter().sum::<usize>());
        let want = |i: usize| (0..i % 7).map(|k| i * k * 3 + 3).collect::<Vec<_>>();
        let all = map(100, sum);
        assert!(all.len() == 100 && all.iter().enumerate().all(|(i, v)| *v == want(i)));
        assert!(!WORKS.get());
        // Threads that ended leave their cores to others. Other tests may use some at the same time.
        assert!((0..1000).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(1));
            BUSY.load(Ordering::Relaxed) == 0
        }));
    }
}
