//! `queue-break-glass`: the one manual path to main when the queue cannot be used.
//!
//! It reads the branch protection of `main`, adds the user to its push whitelist, runs the command with
//! `QUEUE_BREAK_GLASS` set to this process's pid (the marker the pre-push hook lets pass), and restores the exact
//! previous list on every path out, including a panic in this program itself. One line is logged before main is
//! opened.
//!
//! This package depends on neither `cidq` nor `cidf`: a broken queue code or a moving library cannot stop the
//! emergency path. It speaks to the forge with its own small HTTP client (`ureq` with rustls).

pub mod break_glass;
pub mod forge;
pub mod gitproc;
pub mod notice;
pub mod runner;
pub mod settings;
