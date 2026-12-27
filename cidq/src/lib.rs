//! The landing queue of a git forge, as a library and one binary (`cidq`).
//!
//! Workers push their work to `queue/<lane>/<topic>` refs; a queue run merges what waits into a batch on a
//! `queue-batch/**` ref, lets the forge's workflows judge it and lands the green batch on the main branch by fast-forward.
//! This crate holds the pieces: [`land`] (the landing and the job's side of it), [`verdict`] (the decision "green"),
//! [`notice`] (the exact text of every line a run says), [`lock`] (at most one run works at a time; the holder's
//! loop), [`ci`] (CI run inspection and polling) and [`gitproc`] (git as a process; git is the transport), [`qbatch`] (planning of reviewed chains into
//! queue entries) and [`adopt`] (green proposals of an update bot onto main as signed commits).
pub mod adopt;
pub mod batch;
pub mod ci;
pub mod desk;
pub mod gitproc;
pub mod http;
pub mod land;
pub mod landcheck;
pub mod lock;
pub mod notice;
pub mod qbatch;
pub mod reach;
pub mod run;
pub mod verdict;
pub mod workflow;
