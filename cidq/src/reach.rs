//! A forge which does not answer is waited for, without a bound: the run says so once, asks again until it does, and
//! goes on where it was. An answer is never an outage. A request which gets none while the forge answers its version
//! is that request's own fault and is asked [`TRIES`] times in all. Off unless the program turns it on
//! ([`wait_for_the_forge`]: `cidq run` and `cidq land-remote`).
use cidf::http::{Client, Http, Method, Request, Response};
use cidf::{Error, TransportKind};
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, Instant};

/// The pause between two asks.
const PAUSE: Duration = Duration::from_secs(5);
/// How often a request is asked in all while the forge answers.
pub(crate) const TRIES: u32 = 3;

/// The pause, and the question whether the forge is there.
type Forge = (Duration, Rc<dyn Fn() -> bool>);

static WAITED: AtomicI64 = AtomicI64::new(0);

thread_local! {
    static FORGE: RefCell<Option<Forge>> = const { RefCell::new(None) };
    static FAILED: Cell<u32> = const { Cell::new(0) };
}

/// From here on, what this thread reads and writes at the forge at `url` waits for it. Without an address there is no
/// cheap question to ask, and a request is only asked [`TRIES`] times.
pub fn wait_for_the_forge(url: Option<&str>) {
    let Some(url) = url else {
        return wait_for_the_forge_asking(PAUSE, || true);
    };
    let version = format!("{}/api/v1/version", url.trim_end_matches('/'));
    let client = Client::with(crate::http::transport(crate::http::SILENT));
    wait_for_the_forge_asking(PAUSE, move || {
        answered(&client.send(&Request::new(Method::Get, &version)))
    });
}

/// Whether the forge is there: any answer below `500`, and also a certificate which does not hold, since waiting does
/// not change it.
fn answered(answer: &cidf::Result<Response>) -> bool {
    match answer {
        Ok(response) => response.status < 500,
        Err(Error::Transport { kind, .. }) => *kind == TransportKind::Certificate,
        Err(_) => false,
    }
}

/// [`wait_for_the_forge`] with the pause and the question given.
pub fn wait_for_the_forge_asking(pause: Duration, answers: impl Fn() -> bool + 'static) {
    FORGE.set(Some((pause, Rc::new(answers))));
}

/// Whether this thread waits for the forge.
pub(crate) fn waits() -> bool {
    FORGE.with_borrow(Option::is_some)
}

/// The seconds spent waiting so far: no deadline of the run counts them.
pub(crate) fn waited() -> i64 {
    WAITED.load(Ordering::Relaxed)
}

/// The reads of this thread which ended without what they asked for, refused or unanswered.
pub(crate) fn failed() -> u32 {
    FAILED.get()
}

pub(crate) fn note_failed() {
    FAILED.set(FAILED.get() + 1);
}

/// `ask`, and again for as long as `unanswered` says so: without a bound while the forge does not answer either,
/// [`TRIES`] times in all while it does. The last answer is handed on. Where this thread does not wait, `ask` once.
pub(crate) fn patiently<T>(mut ask: impl FnMut() -> T, unanswered: impl Fn(&T) -> bool) -> T {
    let mut answer = ask();
    let Some((pause, there)) = FORGE.with_borrow(Clone::clone) else {
        return answer;
    };
    let mut tries = 1;
    while unanswered(&answer) {
        if there() {
            if tries >= TRIES {
                break;
            }
            tries += 1;
            std::thread::sleep(pause);
        } else {
            until(&*there, pause);
            tries = 1;
        }
        answer = ask();
    }
    answer
}

fn until(answers: &dyn Fn() -> bool, pause: Duration) {
    let since = Instant::now();
    println!("queue: the forge does not answer; this run waits for it and asks again");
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

#[cfg(test)]
mod tests {
    use super::*;

    /// A forge which answers its version from the `after`th question on.
    fn forge(after: u32) -> Rc<Cell<u32>> {
        let asked = Rc::new(Cell::new(0));
        let counted = asked.clone();
        wait_for_the_forge_asking(Duration::ZERO, move || {
            counted.set(counted.get() + 1);
            counted.get() > after
        });
        asked
    }

    fn asks(mut fails: u32) -> u32 {
        let mut made = 0;
        patiently(
            || {
                made += 1;
                let lost = fails > 0;
                fails = fails.saturating_sub(1);
                lost
            },
            |lost| *lost,
        );
        made
    }

    #[test]
    fn a_request_of_a_forge_which_answers_is_asked_three_times_at_most() {
        forge(0);
        assert_eq!(asks(u32::MAX), TRIES);
        assert_eq!(asks(1), 2);
        assert_eq!(asks(0), 1);
    }

    #[test]
    fn a_certificate_which_does_not_hold_is_an_answer() {
        let failed = |kind| {
            answered(&Err(Error::Transport {
                kind,
                detail: String::new(),
            }))
        };
        assert!(failed(TransportKind::Certificate));
        assert!(!failed(TransportKind::Reset));
        assert!(!failed(TransportKind::Timeout));
    }

    #[test]
    fn a_forge_which_does_not_answer_is_waited_for_and_then_asked() {
        let asked = forge(20);
        assert_eq!(asks(1), 2);
        assert_eq!(asked.get(), 21);
    }
}
