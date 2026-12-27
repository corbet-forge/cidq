//! A one-step driver for `cidq::batch`, for the differential proof only (built with `--features testing`).
//!
//!   cidq-batch-driver <workdir> <signed paths> <generated cmd> <automation trailer> <action> [args...]
//!
//! Actions: `build <refs...>`, `reject <ref> <conflict|signed>`, `resolve <ref>`,
//! `regen <refs...>`, `waiting`, `nothing <ref>`, `holds <ref>`, `landed <refs...>`, `fetch`.
//! Say lines print bare on stdout (as the shell's `say` does), statuses as
//! `status: <sha> <state> <description>`, the gone line bare on stderr (as the shell's `>&2`),
//! and the outcome (`kept: ...` / `result: ...`) on stdout.
#![cfg(feature = "testing")]

use cidq::batch::{Batch, BatchConfig};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct ProofSink {
    lines: Arc<Mutex<Vec<String>>>,
    statuses: Arc<Mutex<Vec<(String, String, String)>>>,
}

impl ProofSink {
    fn drain(&self) {
        for l in self.lines.lock().unwrap().drain(..) {
            println!("{l}");
        }
        for (sha, state, desc) in self.statuses.lock().unwrap().drain(..) {
            println!("status: {sha} {state} {desc}");
        }
        let _ = std::io::stdout().flush();
    }
}

impl cidn::Sink for ProofSink {
    fn set_status(&self, sha: &str, status: &cidn::Status) -> cidf::Result<()> {
        self.statuses.lock().unwrap().push((
            sha.to_owned(),
            status.state.as_str().to_owned(),
            status.description.clone(),
        ));
        Ok(())
    }
    fn say(&self, line: &str) {
        self.lines.lock().unwrap().push(line.to_owned());
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (dir, signed, gen, trailer, action, rest) = match args.as_slice() {
        [d, s, g, t, a, r @ ..] => (
            d.as_str(),
            s.as_str(),
            g.as_str(),
            t.as_str(),
            a.as_str(),
            r,
        ),
        _ => {
            eprintln!("usage: cidq-batch-driver <workdir> <signed> <generated> <trailer> <action> [args...]");
            std::process::exit(2);
        }
    };
    let sink = ProofSink::default();
    let cfg = BatchConfig {
        network_pause: BatchConfig::default().network_pause,
        signed_paths: signed.to_owned(),
        generated_cmd: gen.to_owned(),
        generator_lane: std::env::var("QUEUE_GENERATOR_LANE").unwrap_or_default(),
        max_batch: 20,
        automation_trailer: trailer.to_owned(),
    };
    let mut b = Batch::in_dir_with_gone_sink(Path::new(dir), "", &sink, cfg, |line: &str| {
        eprintln!("{line}");
    });
    match action {
        "build" => {
            let refs: Vec<String> = rest.to_vec();
            let kept = b.build(&refs);
            sink.drain();
            println!("kept: {}", kept.join(" "));
        }
        "reject" => {
            let reason = if rest.get(1).map(String::as_str) == Some("signed") {
                cidn::Reason::SignedPaths {
                    paths: signed.to_owned(),
                }
            } else {
                cidn::Reason::Conflict
            };
            b.reject(&rest[0], &reason);
            sink.drain();
            println!("result: rejected");
        }
        "resolve" => {
            let resolved = b.resolve_generated(&rest[0]);
            sink.drain();
            println!(
                "result: {}",
                if resolved { "resolved" } else { "unresolved" }
            );
        }
        "regen" => {
            let mut refs: Vec<String> = rest.to_vec();
            b.regen_after_merge(&mut refs);
            sink.drain();
            println!("result: done");
        }
        "waiting" => {
            println!("waiting: {}", b.waiting().join(" "));
        }
        "nothing" => {
            b.nothing_to_land(&rest[0]);
            sink.drain();
            println!("result: dropped");
        }
        "holds" => {
            println!(
                "result: {}",
                if b.main_holds_ref(&rest[0]) {
                    "holds"
                } else {
                    "differs"
                }
            );
        }
        "landed" => {
            let refs: Vec<String> = rest.to_vec();
            b.landed_cleanup(&refs);
            sink.drain();
            println!("result: cleaned");
        }
        "fetch" => {
            println!("result: {}", b.fetch());
        }
        _ => {
            eprintln!("unknown action: {action}");
            std::process::exit(2);
        }
    }
}
