//! A forge which cannot be reached is waited for, without a bound: the run says so once, asks again until an answer
//! comes, and goes on where it was. Off unless the program turns it on ([`wait_for_the_forge`]: `cidq run` and
//! `cidq land-remote`).
use std::cell::Cell;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

/// The pause between two asks.
pub(crate) const PAUSE: Duration = Duration::from_secs(5);

static WAITED: AtomicI64 = AtomicI64::new(0);

thread_local! {
    static WAITS: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// From here on, what this thread reads and writes at the forge waits for it.
pub fn wait_for_the_forge() {
    wait_for_the_forge_every(PAUSE);
}

/// [`wait_for_the_forge`] with another pause between two asks.
pub fn wait_for_the_forge_every(pause: Duration) {
    WAITS.set(Some(pause));
}

/// The pause between two asks, where the forge is waited for.
pub(crate) fn pause() -> Option<Duration> {
    WAITS.get()
}

/// The seconds spent waiting so far: no deadline of the run counts them.
pub(crate) fn waited() -> i64 {
    WAITED.load(Ordering::Relaxed)
}

/// Ask until `answers` says yes, with `pause` before each ask.
pub(crate) fn until(mut answers: impl FnMut() -> bool, pause: Duration) {
    let since = Instant::now();
    println!("queue: the forge cannot be reached; this run waits for it and asks again");
    loop {
        std::thread::sleep(pause);
        if answers() {
            break;
        }
    }
    let seconds = since.elapsed().as_secs() as i64;
    WAITED.fetch_add(seconds.max(1), Ordering::Relaxed);
    println!("queue: the forge answers again after {seconds} s");
}
