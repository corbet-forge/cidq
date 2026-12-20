//! Running the caller's command, and the signals that reach this process while it runs.
//!
//! Measured on the shell script (child `sleep 3`, signal at 1.0 s):
//! * TERM or HUP to the wrapper alone: the closing request goes out at once and the child keeps running to
//!   its own end, exit 143 / 129.
//! * INT to the wrapper alone: nothing happens until the child ends, then the close, exit is the child's.
//! * INT or TERM to the whole process group: the child dies too, close at once, killed by the signal.
//! * TERM to the child alone: close at once, exit 143.
//!
//! So: TERM/HUP set `close_now` and are never forwarded (the child is left running); INT is only recorded
//! (the shell waits for the child); a signal the group delivers reaches the child directly. The wait loop
//! polls, so a close-now lands at once without a thread owning the child.
use crate::gitproc::code_of;
use crate::notice;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Signals seen while the command runs. `recorded`: the last signal delivered to this process (0 = none).
/// `child_slot`: the child's pid once it runs. `close_now`: a TERM or HUP arrived --- close at once and
/// leave the child running.
#[derive(Clone)]
pub struct Forward {
    pub recorded: Arc<AtomicI32>,
    pub child_slot: Arc<AtomicI32>,
    pub close_now: Arc<AtomicBool>,
    pub seen: Arc<AtomicI32>,
}

impl Default for Forward {
    fn default() -> Self {
        Self::new()
    }
}

impl Forward {
    pub fn new() -> Self {
        Self {
            recorded: Arc::new(AtomicI32::new(0)),
            child_slot: Arc::new(AtomicI32::new(0)),
            close_now: Arc::new(AtomicBool::new(false)),
            seen: Arc::new(AtomicI32::new(0)),
        }
    }

    pub fn signal(&self) -> i32 {
        self.recorded.load(Ordering::SeqCst)
    }

    pub fn close_requested(&self) -> bool {
        self.close_now.load(Ordering::SeqCst)
    }

    /// The signal to close for, if a TERM or HUP was recorded (the race fix reads this after the store).
    pub fn close_signal(&self) -> Option<i32> {
        match self.signal() {
            1 | 15 => Some(self.signal()),
            _ => None,
        }
    }
}

/// Register TERM, INT and HUP. The recording thread only records (and raises `close_now` for TERM/HUP);
/// delivery to the child is the wait loop's business, which is what makes the race fix possible.
pub fn install(forward: &Forward) {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let recorded = Arc::clone(&forward.recorded);
    let close_now = Arc::clone(&forward.close_now);
    let seen = Arc::clone(&forward.seen);
    if let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGTERM, SIGINT, SIGHUP]) {
        std::thread::spawn(move || {
            for signal in signals.forever() {
                recorded.store(signal, Ordering::SeqCst);
                seen.fetch_add(1, Ordering::SeqCst);
                if signal == SIGTERM || signal == SIGHUP {
                    close_now.store(true, Ordering::SeqCst);
                }
            }
        });
    }
}

/// How a command run ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Ran {
    /// The command ended with this shell code (128+n when it died of signal n).
    Exited(i32),
    /// A TERM or HUP to the wrapper arrived while it ran: close at once, the child left running.
    CloseNow,
}

pub trait Runner: Send + Sync {
    fn run(&self, command: &[String], forward: &Forward) -> Ran;
}

/// The real runner.
pub struct ShellRunner;

impl Runner for ShellRunner {
    fn run(&self, command: &[String], forward: &Forward) -> Ran {
        run_command(command, forward)
    }
}

fn run_command(command: &[String], forward: &Forward) -> Ran {
    let pid = std::process::id().to_string();
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..])
        .env("QUEUE_BREAK_GLASS", &pid)
        .env_remove("QUEUE_TOKEN")
        .env_remove("QUEUE_BREAK_TOKEN_SOPS");
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Ran::Exited(match error.kind() {
                std::io::ErrorKind::NotFound => {
                    eprintln!("{}: {}: command not found", notice::NAME, command[0]);
                    127
                }
                std::io::ErrorKind::PermissionDenied => {
                    let words = if std::path::Path::new(&command[0]).is_dir() {
                        "Is a directory"
                    } else {
                        "Permission denied"
                    };
                    eprintln!("{}: {}: {words}", notice::NAME, command[0]);
                    126
                }
                _ => {
                    eprintln!("{}: {}: {error}", notice::NAME, command[0]);
                    127
                }
            });
        }
    };
    // Publish the child, then re-check what was recorded: a TERM that arrived after the caller's check but
    // before this store is acted on here (close at once, child left running) instead of being lost.
    forward
        .child_slot
        .store(child.id() as i32, Ordering::SeqCst);
    if let Some(signal) = forward.close_signal() {
        forward.close_now.store(true, Ordering::SeqCst);
        let _ = signal;
        return Ran::CloseNow;
    }
    // An empty command name spawns nothing on some systems and errors on others; bash says 127.
    if command[0].is_empty() {
        eprintln!("{}: {}: command not found", notice::NAME, command[0]);
        return Ran::Exited(127);
    }
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ran::Exited(code_of(status)),
            Ok(None) => {
                if forward.close_requested() {
                    // Leave the child running: dropping the handle does not kill it.
                    return Ran::CloseNow;
                }
                if let Some(_signal) = forward.close_signal() {
                    forward.close_now.store(true, Ordering::SeqCst);
                    return Ran::CloseNow;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return Ran::Exited(127),
        }
    }
}

/// Send `signal` to the process `pid` (`kill(2)`); a process already gone is not an error.
pub fn kill_pid(pid: i32, signal: i32) {
    use rustix::process::{kill_process, Pid, Signal};
    let Some(pid) = Pid::from_raw(pid) else {
        return;
    };
    let Some(signal) = Signal::from_named_raw(signal) else {
        return;
    };
    let _ = kill_process(pid, signal);
}
