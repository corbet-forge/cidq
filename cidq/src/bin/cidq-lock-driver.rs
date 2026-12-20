//! A one-step driver for `cidq::lock`, for `proof/lock.sh` only (built with `--features testing`).
//!
//! It does one step against the origin of the work checkout named by its arguments, so the proof can interleave
//! shell and Rust steps on the same origin and compare the lock refs and the say lines:
//!
//!   cidq-lock-driver <workdir> <active ids, comma-separated> <action> <run id>
//!
//! Actions: `acquire` (lock_acquire), `acquire-race` (acquire whose first lock_refs read is empty, the shell
//! test's stub: both runs looked while no lock existed, both pushed), `release` (lock_release), and
//! `drain-push-during` (queue_drain with a queue that gains `b` during the first batch). Say lines are printed
//! as `say: <line>`; an acquire prints `taken` or `busy` as its outcome; a drain prints
//! `drain: <code> LANDED(<refs>)` and nothing else.
#![cfg(feature = "testing")]

use cidq::lock::{lock_acquire, lock_refs, lock_release, queue_drain, Gitq, Run};
use std::path::Path;

struct Driver {
    active: Vec<String>,
    queue: Vec<String>,
    pushed_during: bool,
    calls: usize,
    landed: Vec<String>,
}

impl Driver {
    fn remove(&mut self, refs: &[String]) {
        self.queue.retain(|q| !refs.contains(q));
    }
}

impl Run for Driver {
    fn waiting(&mut self) -> Vec<String> {
        self.queue.clone()
    }

    fn process(&mut self, refs: &[String]) -> bool {
        self.calls += 1;
        self.landed.extend(refs.iter().cloned());
        if self.calls == 1 && self.pushed_during {
            self.queue.push("b".to_owned());
        }
        self.remove(refs);
        true
    }

    fn signature(&mut self) -> String {
        "main1".to_owned()
    }

    fn gave_up(&mut self, _refs: &[String]) {}

    fn handover(&mut self, _refs: &[String]) {}

    fn active(&mut self, run_id: &str) -> bool {
        self.active.iter().any(|a| a == run_id)
    }

    fn now(&mut self) -> i64 {
        0
    }

    fn say(&mut self, text: &str) {
        println!("say: {text}");
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (dir, active, action, id) = match args.as_slice() {
        [d, a, act, i] => (d.as_str(), a.as_str(), act.as_str(), i.as_str()),
        _ => {
            eprintln!("usage: cidq-lock-driver <workdir> <active ids> <action> <run id>");
            std::process::exit(2);
        }
    };
    let git = Gitq::in_dir(Path::new(dir), "");
    let active: Vec<String> = active
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect();
    let mut driver = Driver {
        active,
        queue: vec!["a".to_owned()],
        pushed_during: false,
        calls: 0,
        landed: Vec::new(),
    };
    match action {
        "acquire" => {
            println!(
                "{}",
                if lock_acquire(&mut driver, &git, id) {
                    "taken"
                } else {
                    "busy"
                }
            );
        }
        "acquire-race" => {
            // The first read is empty (both runs looked while no lock existed), later reads are real.
            let first = std::cell::Cell::new(true);
            let refs = |g: &Gitq| -> Vec<String> {
                if first.replace(false) {
                    Vec::new()
                } else {
                    lock_refs(g)
                }
            };
            let taken = cidq::lock::acquire_race(&mut driver, &git, id, &refs);
            println!("{}", if taken { "taken" } else { "busy" });
        }
        "release" => lock_release(&git, id),
        "drain-push-during" => {
            driver.pushed_during = true;
            let code = queue_drain(&mut driver, &git, id, None);
            let holders = lock_refs(&git).join(" ");
            println!("drain: {code} LANDED({})", driver.landed.join(" "));
            println!("holders: {holders}");
        }
        _ => {
            eprintln!("unknown action {action}");
            std::process::exit(2);
        }
    }
}
