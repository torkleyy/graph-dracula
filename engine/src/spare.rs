//! Memory that is used again. Large buffers come fresh from the system each time, which takes longer than to fill them.

use std::cell::RefCell;

/// Smaller ones are quick to get.
const LEAST: usize = 1 << 14;
const MOST: usize = 1 << 24;

thread_local! {
    /// Each thread has its own, for as long as it runs.
    static SPARE: RefCell<Vec<Vec<u8>>> = const { RefCell::new(Vec::new()) };
}

/// `n` bytes that may have any content.
pub fn take(n: usize) -> Vec<u8> {
    let fits = |v: &Vec<u8>| v.len() >= n;
    let found = (LEAST..=MOST).contains(&n).then(|| {
        SPARE.with_borrow_mut(|all| all.iter().position(fits).map(|i| all.swap_remove(i)).or_else(|| all.pop()))
    });
    let mut v = found.flatten().unwrap_or_default();
    if v.capacity() < n {
        // Nothing in it is worth a copy.
        return vec![0; n];
    }
    v.resize(n, 0);
    v
}

/// Keeps a buffer that is not needed any more.
pub fn give(mut v: Vec<u8>) {
    if (LEAST..=MOST).contains(&v.capacity()) && !cfg!(target_arch = "wasm32") {
        SPARE.with_borrow_mut(|all| {
            if all.len() < 4 {
                // What is behind the end was written once, too.
                v.resize(v.capacity(), 0);
                all.push(v);
            }
        });
    }
}
